//! MAC of the radio: random access (clause 23.5.1.4), reserved access (23.5.2), fragmentation (23.4.2,
//! 23.4.3), channel change (23.5.4), leaving the channel (23.5.6) and radio downlink failure (23.7.3.1.1)

use std::collections::{BTreeMap, VecDeque};

use tetra_core::{BitBuffer, PhyBlockNum, TdmaTime, TetraAddress};
use tetra_pdus::umac::enums::access_assign_dl_usage::AccessAssignDlUsage;
use tetra_pdus::umac::enums::access_assign_ul_usage::AccessAssignUlUsage;
use tetra_pdus::umac::enums::basic_slotgrant_cap_alloc::BasicSlotgrantCapAlloc;
use tetra_pdus::umac::enums::basic_slotgrant_granting_delay::BasicSlotgrantGrantingDelay;
use tetra_pdus::umac::enums::reservation_requirement::ReservationRequirement;
use tetra_pdus::umac::fields::basic_slotgrant::BasicSlotgrant;
use tetra_pdus::umac::fields::channel_allocation::ChanAllocElement;
use tetra_pdus::umac::pdus::access_assign::AccessAssign;
use tetra_pdus::umac::pdus::mac_access::MacAccess;
use tetra_pdus::umac::pdus::mac_data::MacData;
use tetra_pdus::umac::pdus::mac_end_dl::MacEndDl;
use tetra_pdus::umac::pdus::mac_end_hu::MacEndHu;
use tetra_pdus::umac::pdus::mac_end_ul::MacEndUl;
use tetra_pdus::umac::pdus::mac_frag_dl::MacFragDl;
use tetra_pdus::umac::pdus::mac_frag_ul::MacFragUl;
use tetra_pdus::umac::pdus::mac_resource::MacResource;
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::tmv::TmvUnitdataReqSlot;
use tetra_saps::tmv::enums::logical_chans::LogicalChannel;

use super::{Burst, Habits, MCCH, Rng, bits};

const SCH_F: usize = 268;
const SCH_HU: usize = 92;
/// TM-SDU bits that fit a MAC-ACCESS in a subslot, a MAC-DATA in a slot, and the last fragments
const IN_ACCESS: usize = SCH_HU - 36;
const IN_DATA: usize = SCH_F - 37;
const IN_END_HU: usize = SCH_HU - 7;
const IN_END: usize = SCH_F - 10;

/// Access parameters as the station broadcasts them (SYSINFO, default definition of code A)
const IMM: i32 = 8;
const WT: u32 = 5;
const NU: u32 = 5;
/// Annex B: waiting time for a grant, slots without a further fragment, and ACCESS-ASSIGN PDUs that
/// say that the channel is gone
const T_206: u32 = 18;
const N_203: u32 = 9;
const N_208: u32 = 3;
/// Quality threshold of the radio downlink (annex B), and RADIO_DOWNLINK_TIMEOUT in timeslots as the
/// station broadcasts it
const N_210: i32 = 4;
const RADIO_DOWNLINK_TIMEOUT: i32 = 432;

/// Sizes that a reservation requirement can name, by its value
const REQUIREMENTS: [usize; 14] = [1, 2, 3, 4, 5, 6, 8, 10, 13, 17, 24, 34, 51, 68];

#[derive(Clone, Copy)]
enum Reserved {
    Slot,
    Subslot(PhyBlockNum),
}

/// Random access under way (clause 23.5.1.4)
struct Attempt {
    begun: TdmaTime,
    transmissions: u32,
    /// Frames until the last transmission counts as failed
    wait: u32,
    /// Subslots of the access frame until the chosen one
    countdown: Option<u32>,
}

struct TmSdu {
    bits: String,
    advanced: bool,
}

#[derive(Default)]
pub struct Received {
    pub tm_sdus: Vec<String>,
    pub lost_channel: bool,
    /// Timeslot of a call of its group
    pub group_call: Option<u8>,
}

pub struct Mac {
    issi: u32,
    /// The group it has attached
    pub group: Option<u32>,
    habits: Habits,
    /// The highest timeslot of its channel
    pub ts: u8,
    /// All timeslots of its channel
    slots: [bool; 4],
    /// The uplink slots it has sent in lately, and whether they were granted
    sent: VecDeque<(TdmaTime, bool)>,
    queue: VecDeque<TmSdu>,
    /// What is left of a TM-SDU whose start has been sent
    rest: Option<String>,
    /// The TM-SDU whose start is in a random access that was not answered yet
    unconfirmed: Option<TmSdu>,
    reserved: BTreeMap<i32, Reserved>,
    attempt: Option<Attempt>,
    /// Frames until the radio may go back to random access after it has asked for capacity
    wait_for_grant: u32,
    access_assign: Option<(TdmaTime, AccessAssign)>,
    /// Start of a downlink TM-SDU, and frames since its last fragment
    fragments: Option<(String, u32)>,
    fragments_for_group: bool,
    /// Channel to go to after the slot granted on the current one
    next_channel: Option<([bool; 4], TdmaTime)>,
    /// For each timeslot, in a row
    invalid_access_assigns: [u32; 4],
    /// Radio Downlink Counter (clause 23.7.3.1.1.3)
    downlink_counter: i32,
}

impl Mac {
    pub fn new(issi: u32, habits: Habits) -> Self {
        Mac {
            issi,
            group: None,
            habits,
            ts: MCCH,
            slots: one_slot(MCCH),
            sent: VecDeque::new(),
            queue: VecDeque::new(),
            rest: None,
            unconfirmed: None,
            reserved: BTreeMap::new(),
            attempt: None,
            wait_for_grant: 0,
            access_assign: None,
            fragments: None,
            fragments_for_group: false,
            next_channel: None,
            invalid_access_assigns: [0; 4],
            downlink_counter: RADIO_DOWNLINK_TIMEOUT,
        }
    }

    /// `first`: before everything else that waits
    pub fn send(&mut self, bits: String, advanced: bool, first: bool) {
        let sdu = TmSdu { bits, advanced };
        if first {
            self.queue.push_front(sdu);
        } else {
            self.queue.push_back(sdu);
        }
    }

    /// Something of the LLC is not on the air yet
    pub fn is_sending(&self) -> bool {
        !self.queue.is_empty() || self.rest.is_some() || self.unconfirmed.is_some()
    }

    /// Takes back what has not been sent. Another channel has other links.
    pub fn go_to(&mut self, ts: u8) {
        self.ts = ts;
        self.slots = one_slot(ts);
        self.queue.retain(|sdu| !sdu.advanced);
        self.queue.extend(self.unconfirmed.take().filter(|sdu| !sdu.advanced));
        self.rest = None;
        self.reserved.clear();
        self.attempt = None;
        self.wait_for_grant = 0;
        self.access_assign = None;
        self.fragments = None;
        self.next_channel = None;
        self.invalid_access_assigns = [0; 4];
    }

    /// Obeys a channel allocation
    fn change_channel(&mut self, slots: [bool; 4]) {
        let ts = 1 + slots.iter().rposition(|assigned| *assigned).expect("a timeslot") as u8;
        if ts != self.ts {
            self.go_to(ts);
        } else {
            // The same channel with more or fewer timeslots: it keeps its links and what it has to
            // send, and asks for capacity again
            self.reserved.clear();
            self.attempt = None;
            self.wait_for_grant = 0;
            self.next_channel = None;
            self.invalid_access_assigns = [0; 4];
        }
        self.slots = slots;
    }

    pub fn is_on(&self, ts: u8) -> bool {
        self.slots[ts as usize - 1]
    }

    /// Timeslots of the channel
    pub fn width(&self) -> usize {
        self.slots.iter().filter(|assigned| **assigned).count()
    }

    /// The next slot of the channel (clause 23.3.5: all of them are counted continuously)
    fn next_slot(&self, slot: TdmaTime) -> TdmaTime {
        (1..=4).map(|n| slot.add_timeslots(n)).find(|slot| self.is_on(slot.t)).unwrap()
    }

    /// A half duplex radio without fast switching cannot receive the slot `at` while it sends or
    /// changes over. An uplink slot is on air two slots after the downlink slot with its number.
    /// Returns whether it sends in a granted slot, so that the station knows of it.
    fn is_deaf(&self, at: TdmaTime) -> Option<bool> {
        let near = |(slot, _): &&(TdmaTime, bool)| (1..=3).contains(&at.diff(*slot));
        self.sent.iter().filter(near).map(|(_, granted)| *granted).max()
    }

    fn address(&self) -> Option<TetraAddress> {
        Some(TetraAddress::issi(self.issi))
    }

    // ---- Uplink -----------------------------------------------------------------------------------

    pub fn uplink(&mut self, at: TdmaTime, rng: &mut Rng) -> Option<Burst> {
        if !self.is_on(at.t) {
            return None;
        }
        let burst = if let Some(reserved) = self.reserved.remove(&at.to_int()) {
            self.attempt = None;
            let (block, bits) = match reserved {
                Reserved::Slot => (PhyBlockNum::Both, self.fill_slot()),
                Reserved::Subslot(block) => (block, self.fill_subslot(false)),
            };
            Some(Burst {
                block,
                bits,
                reserved: true,
            })
        } else {
            self.random_access(at, rng)
        };
        if let Some(burst) = &burst {
            self.sent.push_back((at, burst.reserved));
            if self.sent.len() > 4 {
                self.sent.pop_front();
            }
        }
        if let Some((slots, after)) = self.next_channel
            && at.diff(after) >= 0
        {
            self.change_channel(slots);
        }
        burst
    }

    fn random_access(&mut self, at: TdmaTime, rng: &mut Rng) -> Option<Burst> {
        let waits_for_slot = !self.reserved.is_empty() || self.wait_for_grant > 0;
        if waits_for_slot || !self.is_sending() || self.next_channel.is_some() {
            return None;
        }
        let attempt = self.attempt.get_or_insert(Attempt {
            begun: at,
            transmissions: 0,
            wait: 0,
            countdown: None,
        });
        if attempt.wait > 0 {
            return None;
        }
        if attempt.transmissions >= NU {
            // Reported to the LLC, which repeats what it has to
            self.attempt = None;
            self.unconfirmed = None;
            self.rest = None;
            self.queue.pop_front();
            return None;
        }
        let (_, access_assign) = self.access_assign.as_ref().filter(|(heard, _)| *heard == at)?;
        let common = self.ts == MCCH;
        let fields = match access_assign.ul_usage {
            AccessAssignUlUsage::CommonOnly if common => [access_assign.f1_af1, access_assign.f2_af2],
            AccessAssignUlUsage::AssignedOnly if !common => [access_assign.f2_af; 2],
            AccessAssignUlUsage::CommonAndAssigned => [access_assign.f2_af; 2],
            _ => return None,
        };
        // Base frame-length 0: reserved, 1: linearization, 2: ongoing access frame, then the lengths
        const LENGTHS: [u32; 13] = [1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 20, 24, 32];
        let open = fields.map(|field| field.map(|f| f.base_frame_len).filter(|len| *len >= 2));
        let chosen = if attempt.transmissions == 0 && at.diff(attempt.begun) <= IMM * 4 {
            match open {
                [Some(_), Some(_)] => rng.below(2) as usize,
                [Some(_), None] => 0,
                [None, Some(_)] => 1,
                [None, None] => return None,
            }
        } else {
            let mut chosen = None;
            for (subslot, frame_length) in open.into_iter().enumerate() {
                let Some(frame_length) = frame_length else {
                    continue;
                };
                if attempt.countdown.is_none() && frame_length >= 3 {
                    attempt.countdown = Some(1 + rng.below(LENGTHS[frame_length as usize - 3]));
                }
                if let Some(countdown) = &mut attempt.countdown {
                    *countdown -= 1;
                    if *countdown == 0 {
                        chosen = Some(subslot);
                        break;
                    }
                }
            }
            chosen?
        };
        attempt.countdown = None;
        attempt.transmissions += 1;
        attempt.wait = WT + 1;
        Some(Burst {
            block: [PhyBlockNum::Block1, PhyBlockNum::Block2][chosen],
            bits: self.fill_subslot(true),
            reserved: false,
        })
    }

    /// Reservation requirement for everything that is still to be sent (clause 23.5.2.1)
    fn requirement(&self) -> Option<ReservationRequirement> {
        let (mut slots, mut subslots) = (0, 0);
        match self.rest.as_ref().map(String::len) {
            Some(len) if len <= IN_END_HU => subslots += 1,
            Some(len) => slots += len.saturating_sub(IN_END).div_ceil(SCH_F - 4) + 1,
            None => {}
        }
        for sdu in &self.queue {
            if sdu.bits.len() <= IN_ACCESS && !(sdu.advanced && self.habits.asks_for_a_slot_first) {
                subslots += 1;
            } else {
                slots += sdu.bits.len().saturating_sub(IN_DATA).div_ceil(SCH_F - 10) + 1;
            }
        }
        if slots == 0 && subslots == 1 {
            return Some(ReservationRequirement::Req1Subslot);
        }
        let needed = slots + (subslots > 0) as usize;
        if needed == 0 {
            return None;
        }
        // Rounded down, but a fragmented message has to get all it needs
        let index = if self.rest.is_some() {
            REQUIREMENTS
                .iter()
                .position(|size| *size >= needed)
                .unwrap_or(REQUIREMENTS.len() - 1)
        } else {
            REQUIREMENTS.iter().rposition(|size| *size <= needed).unwrap()
        };
        Some(ReservationRequirement::try_from(index as u64 + 1).unwrap())
    }

    /// After a block without a reservation requirement no other granted slot is used (23.5.2.3.1)
    fn after_block(&mut self, asked: bool) {
        self.wait_for_grant = if asked { T_206 } else { 0 };
        if !asked {
            self.reserved.clear();
        }
    }

    /// SCH/HU: one message, or its start
    fn fill_subslot(&mut self, by_random_access: bool) -> String {
        if by_random_access && let Some(sdu) = self.unconfirmed.take() {
            // Not answered: the same once more
            self.rest = None;
            self.queue.push_front(sdu);
        }
        let addr = self.address();
        let header = |fill_bits, length_ind, frag_flag, reservation_req| {
            bits(|buf| {
                MacAccess {
                    fill_bits,
                    encrypted: false,
                    addr,
                    event_label: None,
                    length_ind,
                    frag_flag,
                    reservation_req,
                }
                .to_bitbuf(buf)
            })
        };
        if let Some(rest) = self.rest.take_if(|rest| rest.len() <= IN_END_HU) {
            let requirement = self.requirement();
            self.after_block(requirement.is_some());
            let pdu = last_pdu(&rest, SCH_HU, requirement, |fill_bits, length_ind, reservation_req| {
                bits(|buf| {
                    MacEndHu {
                        fill_bits,
                        length_ind,
                        reservation_req,
                    }
                    .to_bitbuf(buf)
                })
            });
            return finished(pdu, SCH_HU, |fill| header(fill, Some(0), None, None));
        }
        let whole_slot = |sdu: &TmSdu| sdu.advanced && (self.habits.asks_for_a_slot_first || sdu.bits.len() > IN_ACCESS);
        let message = match self.queue.front() {
            Some(sdu) if self.rest.is_none() && !whole_slot(sdu) => self.queue.pop_front(),
            _ => None,
        };
        let Some(message) = message else {
            // Only the reservation requirement, or a null PDU if there is nothing to send
            let requirement = self.requirement();
            self.after_block(requirement.is_some());
            return match requirement {
                Some(_) => filled(|fill| header(fill, None, Some(false), requirement), "", SCH_HU),
                None => filled(|fill| header(fill, Some(0), None, None), "", SCH_HU),
            };
        };
        let bits = if message.bits.len() <= IN_ACCESS {
            let requirement = self.requirement();
            self.after_block(requirement.is_some());
            let pdu = last_pdu(&message.bits, SCH_HU, requirement, |fill, length, requirement| {
                header(fill, length, requirement.map(|_| false), requirement)
            });
            finished(pdu, SCH_HU, |fill| header(fill, Some(0), None, None))
        } else {
            let (start, rest) = message.bits.split_at(IN_ACCESS);
            self.rest = Some(rest.to_owned());
            let requirement = self.requirement();
            self.after_block(true);
            header(false, None, Some(true), requirement) + start
        };
        if by_random_access {
            self.wait_for_grant = 0;
            self.unconfirmed = Some(message);
        }
        bits
    }

    /// SCH/F: a fragment, or as many messages as fit
    fn fill_slot(&mut self) -> String {
        if let Some(rest) = self.rest.take_if(|rest| rest.len() > IN_END) {
            let (now, later) = rest.split_at(SCH_F - 4);
            self.rest = Some(later.to_owned());
            self.wait_for_grant = T_206;
            return bits(|buf| MacFragUl { fill_bits: false }.to_bitbuf(buf)) + now;
        }
        let addr = self.address();
        let data = |fill_bits, length_ind, frag_flag, reservation_req| {
            bits(|buf| {
                MacData {
                    fill_bits,
                    encrypted: false,
                    addr,
                    event_label: None,
                    length_ind,
                    frag_flag,
                    reservation_req,
                }
                .to_bitbuf(buf)
            })
        };
        let end = |fill_bits, length_ind, reservation_req| {
            bits(|buf| {
                MacEndUl {
                    fill_bits,
                    length_ind,
                    reservation_req,
                }
                .to_bitbuf(buf)
                .unwrap()
            })
        };
        let mut block = String::new();
        // The PDU that is last so far: header length and TM-SDU
        let mut last: Option<(bool, String)> = self.rest.take().map(|rest| (true, rest));
        loop {
            let used = last
                .as_ref()
                .map_or(0, |(is_end, sdu)| (if *is_end { 10 } else { 37 } + sdu.len()).next_multiple_of(8));
            let room = (SCH_F - block.len()).saturating_sub(used);
            let fits = self.queue.front().is_some_and(|sdu| 37 + sdu.bits.len() <= room);
            if !fits || (last.is_some() && !self.habits.associates) {
                break;
            }
            if let Some((is_end, sdu)) = last.take() {
                block += &if is_end {
                    with_length(&sdu, |fill, length| end(fill, Some(length), None))
                } else {
                    with_length(&sdu, |fill, length| data(fill, Some(length), None, None))
                };
            }
            last = self.queue.pop_front().map(|sdu| (false, sdu.bits));
        }
        let room = SCH_F - block.len();
        let Some((is_end, sdu)) = last else {
            if let Some(message) = self.queue.pop_front() {
                // Too long for one slot
                let (start, rest) = message.bits.split_at(SCH_F - 36);
                self.rest = Some(rest.to_owned());
                let requirement = self.requirement();
                self.after_block(true);
                return data(false, None, Some(true), requirement) + start;
            }
            self.after_block(false);
            return filled(|fill| data(fill, Some(0), None, None), "", SCH_F);
        };
        let requirement = self.requirement();
        self.after_block(requirement.is_some());
        block += &if is_end {
            last_pdu(&sdu, room, requirement, end)
        } else {
            last_pdu(&sdu, room, requirement, |fill, length, requirement| {
                data(fill, length, requirement.map(|_| false), requirement)
            })
        };
        finished(block, SCH_F, |fill| data(fill, Some(0), None, None))
    }

    // ---- Downlink ---------------------------------------------------------------------------------

    /// One of the slots of the channel
    pub fn downlink(&mut self, at: TdmaTime, slot: Option<&TmvUnitdataReqSlot>) -> Received {
        let deaf = self.is_deaf(at);
        // What it misses because of a random access is bad luck
        if deaf == Some(true)
            && let Some(block) = slot.and_then(|slot| slot.blk1.as_ref())
            && self.is_addressed(&block.mac_block.to_bitstr(), block.logical_channel)
        {
            panic!("a PDU for {} at {at}, while it sends in a slot the station gave it", self.issi);
        }
        if at.t != self.ts {
            let mut received = Received::default();
            if let Some(slot) = slot.filter(|_| deaf.is_none()) {
                self.listen(at, slot, &mut received);
            }
            return received;
        }
        // Once per frame
        self.wait_for_grant = self.wait_for_grant.saturating_sub(1);
        if let Some(attempt) = &mut self.attempt {
            attempt.wait = attempt.wait.saturating_sub(1);
        }
        if let Some((_, frames)) = &mut self.fragments {
            *frames += 1;
            if *frames > N_203 {
                self.fragments = None;
            }
        }
        let mut received = Received::default();
        if deaf.is_some() {
            return received;
        }
        // On its channel a radio does not receive a slot with BSCH, except for the one that every
        // channel has in frame 18 (clause 9.5.1b, note)
        let slot = slot.filter(|slot| {
            let is_sync = slot.blk1.as_ref().is_some_and(|block| block.logical_channel == LogicalChannel::Bsch);
            !is_sync || (at.f == 18 && (at.m + at.t) % 4 == 3)
        });
        // One slot per frame
        const N: i32 = 4;
        let change = if slot.is_some() { N } else { -N * N_210 };
        self.downlink_counter = (self.downlink_counter + change).min(RADIO_DOWNLINK_TIMEOUT);
        if self.downlink_counter <= 0 {
            // Radio downlink failure: the radio looks for the cell again
            self.downlink_counter = RADIO_DOWNLINK_TIMEOUT;
            received.lost_channel = self.ts != MCCH;
            self.go_to(MCCH);
            return received;
        }
        let Some(slot) = slot else {
            // Case ii of clause 23.4.3.1.1
            self.fragments = None;
            return received;
        };
        self.listen(at, slot, &mut received);
        received
    }

    /// The start of a PDU in the block is for this radio
    fn is_addressed(&self, block: &str, channel: LogicalChannel) -> bool {
        channel == LogicalChannel::SchF
            && block.starts_with("00")
            && MacResource::from_bitbuf(&mut BitBuffer::from_bitstr(block))
                .is_ok_and(|pdu| !pdu.is_null_pdu() && pdu.addr.is_some_and(|addr| addr.ssi == self.issi || Some(addr.ssi) == self.group))
    }

    fn listen(&mut self, at: TdmaTime, slot: &TmvUnitdataReqSlot, received: &mut Received) {
        if at.f != 18 {
            let mut aach = slot.bbk.as_ref().expect("an AACH in every slot").mac_block.clone();
            let access_assign = AccessAssign::from_bitbuf(&mut aach).expect("a valid AACH");
            let gone = self.ts != MCCH && access_assign.dl_usage != AccessAssignDlUsage::AssignedControl;
            let invalid = &mut self.invalid_access_assigns[at.t as usize - 1];
            *invalid = if gone { *invalid + 1 } else { 0 };
            let invalid = *invalid;
            self.access_assign = Some((at, access_assign));
            if invalid == N_208 {
                self.go_to(MCCH);
                received.lost_channel = true;
                return;
            }
        }
        if let Some(block) = slot.blk1.as_ref().filter(|block| block.logical_channel == LogicalChannel::SchF) {
            self.block(at, &block.mac_block.to_bitstr(), received);
        }
    }

    /// The PDUs in a MAC block, one after the other (clause 23.4.3.3)
    fn block(&mut self, at: TdmaTime, block: &str, received: &mut Received) {
        let mut at_bit = 0;
        while at_bit + 16 <= block.len() {
            let mut buf = BitBuffer::from_bitstr(&block[at_bit..]);
            let end_of = |length_ind: u8| (at_bit + length_ind as usize * 8).min(block.len());
            match &block[at_bit..at_bit + 3] {
                "000" | "001" => {
                    let pdu = MacResource::from_bitbuf(&mut buf).expect("a valid MAC-RESOURCE");
                    if pdu.is_null_pdu() {
                        return;
                    }
                    let fragmented = pdu.length_ind == 0b111111;
                    let end = if fragmented { block.len() } else { end_of(pdu.length_ind) };
                    let sdu = without_fill(&block[at_bit + buf.get_pos()..end], pdu.fill_bits);
                    at_bit = end;
                    if self.group.is_some() && pdu.addr.map(|addr| addr.ssi) == self.group {
                        assert!(!sdu.is_empty() && pdu.usage_marker.is_some(), "only calls are sent to the group");
                        if fragmented {
                            self.fragments = Some((sdu, 0));
                            self.fragments_for_group = true;
                            continue;
                        }
                        received.group_call = called_to(pdu.chan_alloc_element);
                        return;
                    }
                    if pdu.addr.map(|addr| addr.ssi) != Some(self.issi) {
                        // Fragments that follow belong to the other radio
                        if fragmented {
                            self.fragments = None;
                        }
                        continue;
                    }
                    if pdu.random_access_flag {
                        self.attempt = None;
                        self.unconfirmed = None;
                        if self.is_sending() {
                            self.wait_for_grant = T_206;
                        }
                    }
                    if fragmented {
                        assert!(pdu.chan_alloc_element.is_none(), "goes into the MAC-END");
                        self.fragments = Some((sdu, 0));
                        self.fragments_for_group = false;
                        self.granted(at, pdu.slot_granting_element);
                        continue;
                    }
                    self.complete(at, sdu, pdu.slot_granting_element, pdu.chan_alloc_element, received);
                }
                "010" => {
                    let pdu = MacFragDl::from_bitbuf(&mut buf).expect("a valid MAC-FRAG");
                    if let Some((sdu, frames)) = &mut self.fragments {
                        *sdu += &without_fill(&block[at_bit + buf.get_pos()..], pdu.fill_bits);
                        *frames = 0;
                    }
                    return;
                }
                "011" => {
                    let pdu = MacEndDl::from_bitbuf(&mut buf).expect("a valid MAC-END");
                    let end = end_of(pdu.length_ind);
                    let sdu = without_fill(&block[at_bit + buf.get_pos()..end], pdu.fill_bits);
                    at_bit = end;
                    if self.fragments.is_some() && self.fragments_for_group {
                        self.fragments = None;
                        received.group_call = called_to(pdu.chan_alloc_element);
                        return;
                    }
                    if let Some((start, _)) = self.fragments.take() {
                        self.complete(at, start + &sdu, pdu.slot_granting_element, pdu.chan_alloc_element, received);
                    }
                }
                _ => return,
            }
        }
    }

    fn complete(
        &mut self,
        at: TdmaTime,
        sdu: String,
        grant: Option<BasicSlotgrant>,
        allocation: Option<ChanAllocElement>,
        received: &mut Received,
    ) {
        self.granted(at, grant);
        if !sdu.is_empty() {
            received.tm_sdus.push(sdu);
        }
        let Some(allocation) = allocation else {
            return;
        };
        let slots = match allocation.alloc_type {
            ChanAllocType::QuitAndGo if allocation.ts_assigned == [false; 4] => one_slot(MCCH),
            _ => allocation.ts_assigned,
        };
        if slots == self.slots {
            return;
        }
        match self.reserved.last_key_value() {
            Some((slot, _)) if self.habits.acknowledges_before_moving => {
                self.next_channel = Some((slots, TdmaTime::from_int(*slot)));
            }
            _ => self.change_channel(slots),
        }
    }

    /// Slot grant received in the downlink slot `at` (clause 23.5.2.2.2 and 23.5.2.2.4)
    fn granted(&mut self, at: TdmaTime, grant: Option<BasicSlotgrant>) {
        let Some(grant) = grant else {
            return;
        };
        self.attempt = None;
        self.wait_for_grant = T_206;
        // Common linearization, in the whole slot or its first half
        let linearization = |slot: TdmaTime| slot.f == 18 && (slot.m + slot.t) % 4 == 3;
        let mut slot = match grant.granting_delay {
            BasicSlotgrantGrantingDelay::AllocStartsAtOpportunityInFr18 => {
                let mut slot = self.next_slot(at);
                while slot.f != 18 {
                    slot = self.next_slot(slot);
                }
                slot
            }
            BasicSlotgrantGrantingDelay::WaitForAnotherSlotgrantMessage => return,
            BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity => at,
            BasicSlotgrantGrantingDelay::DelayNOpportunities(n) => (0..n).fold(at, |slot, _| self.next_slot(slot)),
        };
        let mut granted = Vec::new();
        match grant.capacity_allocation {
            BasicSlotgrantCapAlloc::FirstSubslotGranted => granted.push((slot, Reserved::Subslot(PhyBlockNum::Block1))),
            BasicSlotgrantCapAlloc::SecondSubslotGranted => granted.push((slot, Reserved::Subslot(PhyBlockNum::Block2))),
            slots => {
                for n in 0..REQUIREMENTS[slots as usize - 1] {
                    while n > 0 && linearization(slot) {
                        slot = self.next_slot(slot);
                    }
                    granted.push((slot, Reserved::Slot));
                    slot = self.next_slot(slot);
                }
            }
        }
        if linearization(granted[0].0) {
            // On a busy MCCH the station sends a grant later than it was meant
            assert!(self.ts == MCCH, "a grant must not start in a slot for linearization");
            return;
        }
        self.wait_for_grant = 0;
        self.reserved
            .extend(granted.into_iter().map(|(slot, reserved)| (slot.to_int(), reserved)));
    }
}

/// The timeslot of the call that a group is sent to
fn called_to(alloc: Option<ChanAllocElement>) -> Option<u8> {
    let alloc = alloc.expect("a call has a channel");
    alloc.ts_assigned.iter().position(|&set| set).map(|i| i as u8 + 1)
}

fn one_slot(ts: u8) -> [bool; 4] {
    std::array::from_fn(|i| i + 1 == ts as usize)
}

/// Fill bits: a one, then zeros (clause 23.4.3.2)
fn fill_bits(len: usize) -> String {
    (0..len).map(|i| if i == 0 { '1' } else { '0' }).collect()
}

fn without_fill(sdu: &str, has_fill: bool) -> String {
    let len = if has_fill {
        sdu.rfind('1').expect("fill bits start with a one")
    } else {
        sdu.len()
    };
    sdu[..len].to_owned()
}

/// A PDU of exactly `len` bits
fn filled(header: impl Fn(bool) -> String, sdu: &str, len: usize) -> String {
    let fill = len - header(true).len() - sdu.len();
    header(fill > 0) + sdu + &fill_bits(fill)
}

/// A PDU with its length in octets
fn with_length(sdu: &str, header: impl Fn(bool, u8) -> String) -> String {
    let octets = (header(true, 1).len() + sdu.len()).div_ceil(8);
    filled(|fill| header(fill, octets as u8), sdu, octets * 8)
}

/// The last PDU in a block with `room` bits left: with a reservation requirement and up to the end of
/// the block, or with its length
fn last_pdu(
    sdu: &str,
    room: usize,
    requirement: Option<ReservationRequirement>,
    header: impl Fn(bool, Option<u8>, Option<ReservationRequirement>) -> String,
) -> String {
    if requirement.is_some() {
        return filled(|fill| header(fill, None, requirement), sdu, room);
    }
    let octets = (header(true, Some(1), None).len() + sdu.len()).div_ceil(8);
    // The end of the block cuts off the last octet
    filled(|fill| header(fill, Some(octets as u8), None), sdu, room.min(octets * 8))
}

/// Up to the end of a block nothing more is to be said: a null PDU if it fits, and fill bits
fn finished(block: String, len: usize, null_pdu: impl Fn(bool) -> String) -> String {
    let room = len - block.len();
    let rest = if room >= null_pdu(false).len() {
        filled(null_pdu, "", room)
    } else {
        fill_bits(room)
    };
    block + &rest
}
