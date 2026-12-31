use tetra_core::{
    BitBuffer, Direction, LinkId, PhyBlockNum, PhysicalChannel, SsiType, TdmaTime, TetraAddress, Todo, TxReporter, unimplemented_log,
};
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::{
    control::call_control::{Circuit, CircuitDlMediaSource},
    tmv::{TmvUnitdataReq, TmvUnitdataReqSlot, enums::logical_chans::LogicalChannel},
};

use tetra_pdus::{
    llc::{
        enums::{al_disc_report::AlDiscReport, al_setup_report::AlSetupReport, llc_pdu_type::LlcPduType},
        pdus::{al_data::AlData, al_disc::AlDisc, al_setup::AlSetup},
    },
    mle::pdus::{d_mle_sync::DMleSync, d_mle_sysinfo::DMleSysinfo},
    umac::{
        enums::{
            access_assign_dl_usage::AccessAssignDlUsage, access_assign_ul_usage::AccessAssignUlUsage,
            basic_slotgrant_cap_alloc::BasicSlotgrantCapAlloc, basic_slotgrant_granting_delay::BasicSlotgrantGrantingDelay,
            reservation_requirement::ReservationRequirement,
        },
        fields::{basic_slotgrant::BasicSlotgrant, channel_allocation::ChanAllocElement},
        pdus::{
            access_assign::{AccessAssign, AccessField},
            access_assign_fr18::AccessAssignFr18,
            mac_end_dl::MacEndDl,
            mac_resource::MacResource,
            mac_sync::MacSync,
            mac_sysinfo::MacSysinfo,
        },
    },
};

use crate::{
    lmac::components::scrambler,
    umac::subcomp::{bs_frag::BsFragger, circuit_mgr::CircuitMgr, fillbits},
};

/// We submit this many TX timeslots ahead of the current time
pub const MACSCHED_TX_AHEAD: usize = 1;

// We schedule up to this many frames ahead
pub const MACSCHED_NUM_FRAMES: usize = 18;

/// Largest granting delay representable in the 4-bit basic slot granting delay field
/// (EN 300 392-2 cl. 21.5.6); 14 and 15 are reserved codes.
pub const MAX_GRANTING_DELAY_OPPORTUNITIES: usize = 13;

const NULL_PDU_LEN_BITS: usize = 16;

pub const SCH_HD_CAP: usize = 124;
pub const SCH_F_CAP: usize = 268;
pub const TCH_S_CAP: usize = 274;

/// Number of timeslots the scheduler operates on. May become larger when secondary carriers are supported.
pub const NUM_TIMESLOTS: usize = 4;

/// How long an MS is taken to be on a packet data channel after it was last heard there, in TDMA
/// frames (~56.67 ms each): 12 s. It must outlast the SNDCP READY timer handed to the MS (10 s),
/// because until that timer expires the MS stays on the channel and expects it to remain assigned.
pub const PDCH_HOLD_FRAMES: u32 = 212;

/// How long an MS is remembered after its time on a packet data channel, 10 minutes like the STANDBY
/// timer of its PDP contexts
const PDCH_MEMORY_FRAMES: u32 = 10_588;

/// Most uplink slots granted at once on a packet data channel, so that one MS with a lot to send
/// does not keep the others on the channel from asking.
const PDCH_MAX_GRANT_SLOTS: usize = 8;
/// In timeslots: how long an MS may go on asking for capacity on a packet data channel that a call
/// has taken. It leaves after N.208 = 3 frames of the call (TS 100 392-2 clause 23.5.6.1.1), and
/// later if it could not hear them because it was sending.
const PDCH_EVICTED_TIMESLOTS: i32 = 6 * 4;
/// The same on a channel with several timeslots, where an MS without duplex hears nothing while it
/// sends. It has to hear soon when a call takes one of the timeslots.
const PDCH_MAX_GRANT_MULTI_SLOT: usize = 4;

/// Bits of a "basic slot granting" element in a MAC-RESOURCE PDU (TS 100 392-2 clause 21.5.6)
const SLOT_GRANT_LEN: usize = 8;

fn llc_pdu_type(tm_sdu: &BitBuffer) -> Option<LlcPduType> {
    tm_sdu.peek_bits_startoffset(0, 4).and_then(|t| LlcPduType::try_from(t).ok())
}

/// True for an AL-DATA or AL-FINAL PDU, which carries a segment of the advanced link.
fn is_al_data(tm_sdu: &BitBuffer) -> bool {
    llc_pdu_type(tm_sdu) == Some(LlcPduType::AlDataAlFinal)
}

/// True for an LLC PDU that the MS answers on layer 2: acknowledged data of the basic link, a
/// segment of the advanced link that asks for the acknowledgement, and a request to set up or
/// disconnect that link (TS 100 392-2 clauses 22.3.2.3 and 22.3.3).
fn awaits_l2_answer(tm_sdu: &BitBuffer) -> bool {
    let mut pdu = tm_sdu.clone();
    pdu.seek(0);
    match llc_pdu_type(tm_sdu) {
        Some(LlcPduType::BlAdata | LlcPduType::BlData | LlcPduType::BlAdataFcs | LlcPduType::BlDataFcs) => true,
        Some(LlcPduType::AlDataAlFinal) => AlData::from_bitbuf(&mut pdu).is_ok_and(|p| p.ack_requested),
        Some(LlcPduType::AlSetup) => AlSetup::from_bitbuf(&mut pdu).is_ok_and(|p| p.report != AlSetupReport::Success),
        Some(LlcPduType::AlDisc) => AlDisc::from_bitbuf(&mut pdu).is_ok_and(|p| p.report == AlDiscReport::Close),
        _ => false,
    }
}

/// An MS that SNDCP has moved to a packet data channel (PDCH).
#[derive(Debug, Clone, Copy)]
struct PdchMs {
    ssi: u32,
    /// The timeslot everything for the MS is queued on
    ts: u8,
    /// The timeslots of its channel, `ts` among them. All slots of a multi-slot channel are
    /// equivalent for signalling (TS 100 392-2 clause 23.3.5).
    slots: [bool; 4],
    /// The timeslots of a channel allocation that is still in the queue
    next_slots: Option<[bool; 4]>,
    /// A call has taken a timeslot, and the allocation that tells the MS so is still in the queue.
    /// Until then the MS counts granting delays on more slots than are left.
    uninformed: bool,
    turnaround: Turnaround,
    /// Until it counts as gone, or once it is released, until it is forgotten
    frames_left: u32,
    /// The downlink slot its channel allocation went out in. An uplink sent elsewhere before that has
    /// only crossed with the allocation.
    sent_at: Option<TdmaTime>,
    stay: PdchStay,
    /// What its last uplink block said about capacity, until a downlink slot answers it.
    asks: Option<PdchAsks>,
}

impl PdchMs {
    /// Its channel has this timeslot
    fn is_on(&self, ts: u8) -> bool {
        self.slots[ts as usize - 1]
    }

    /// It may send on this timeslot. That includes the ones a call has taken without its knowledge.
    fn sends_on(&self, ts: u8) -> bool {
        self.is_on(ts) || (self.uninformed && (2..=4).contains(&ts))
    }

    /// Its channel has this timeslot, or will have it when the allocation has gone out
    fn occupies(&self, ts: u8) -> bool {
        self.is_on(ts) || self.next_slots.is_some_and(|slots| slots[ts as usize - 1])
    }
}

/// How an MS changes between receiving and transmitting (TS 100 392-2 clause 23.1.3.1), from its
/// "class of MS" (clause 16.10.5)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Turnaround {
    /// Not between two slots that follow each other
    #[default]
    Slow,
    /// Between two slots that follow each other
    Fast,
    /// Receives and transmits at the same time
    Duplex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PdchStay {
    OnChannel,
    /// Told to leave. The slot stays an assigned channel until everything queued for the MS there has
    /// gone out.
    Leaving,
    /// Gone, unless it has not heard that. It is still on the channel then, and asks there for
    /// capacity.
    Released,
}

/// What an uplink block of an MS on a packet data channel says about its need for capacity.
#[derive(Debug, Clone, Copy)]
enum PdchAsks {
    /// No reservation requirement: the MS uses none of the slots it still has (TS 100 392-2 clause
    /// 23.5.2.3.1).
    Nothing,
    Capacity {
        addr: TetraAddress,
        requirement: ReservationRequirement,
        /// The block starts a fragmented message. It has to be granted in full, because the
        /// fragments that follow cannot ask again.
        fragmented: bool,
        /// Asked by random access: the MS has no slots left, or does not know of them.
        random_access: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarrierDownlinkMode {
    PrimaryMcch,
    SecondaryBcchNoMcch,
    TrafficOnly,
}

impl CarrierDownlinkMode {
    fn emit_bcch(self) -> bool {
        matches!(self, Self::PrimaryMcch | Self::SecondaryBcchNoMcch)
    }

    fn allow_mcch(self) -> bool {
        matches!(self, Self::PrimaryMcch)
    }

    fn allow_common_control_aach(self) -> bool {
        matches!(self, Self::PrimaryMcch)
    }

    fn allow_assigned_traffic_ts1(self) -> bool {
        matches!(self, Self::SecondaryBcchNoMcch | Self::TrafficOnly)
    }
}

/// Whether this BNCH carries the SYSINFO variant with the extended services broadcast (security
/// information element, EN 300 392-7 clause 6.2.0 and Table A.104) instead of the default
/// definition for access code A. With air interface encryption the two alternate by frame, so the
/// MCCH (timeslot 1) carries the security element regularly (clause 6.2.0.0: "should ensure regular
/// broadcast"). Without it the cell keeps the rotation by timeslot it had up to v0.5.13: on the MCCH
/// only the default definition, as Motorola radios (MTP6650, MXP600) registered with; the security
/// element has no meaning on such a cell (Table A.104 note 1).
pub(crate) fn sysinfo_with_ext_services(ts: TdmaTime, aie_service: bool) -> bool {
    if aie_service { ts.f % 2 == 0 } else { ts.t % 2 == 0 }
}

#[derive(Clone, Debug)]
pub struct PrecomputedUmacPdus {
    pub mac_sysinfo1: MacSysinfo,
    pub mac_sysinfo2: MacSysinfo,
    pub mle_sysinfo: DMleSysinfo,
    pub mac_sync: MacSync,
    pub mle_sync: DMleSync,
}

#[derive(Debug)]
pub struct TimeslotSchedule {
    pub ul1: Option<u32>,
    pub ul2: Option<u32>,
    /// Usage marker (4-62) issued to an MS that received a multi-slot grant.
    /// When set, AACH for this slot signals `Traffic(marker)` so the MS knows
    /// the slot is reserved for it. The marker remains until both ul1 and ul2
    /// are consumed/freed.
    ///
    /// Per ETSI TS 100 392-2 §23.5.1: usage markers 0 (= unallocated) and
    /// 1-3 are reserved. 63 (= common linearisation channel) is reserved.
    /// Valid range for BS-assigned reservations is 4..=62.
    pub usage_marker: Option<u8>,
    // pub dl: Option<TmvUnitdataReq>,
}

impl TimeslotSchedule {
    fn take_back(&mut self, ssi: u32) {
        if self.ul2 == Some(ssi) {
            self.ul2 = None;
        }
        // A first subslot stays reserved as long as the second is somebody else's
        if self.ul1 == Some(ssi) && self.ul2.is_none() {
            self.ul1 = None;
            self.usage_marker = None;
        }
    }
}

// #[derive(Debug)]
pub struct BsChannelScheduler {
    pub cur_dltime: TdmaTime,
    /// True once this tick's downlink slot (`cur_dltime` + `MACSCHED_TX_AHEAD`) has been built.
    /// A grant enqueued after that can only go out in a later downlink slot.
    dl_built_this_tick: bool,
    carrier_num: u16,
    downlink_mode: CarrierDownlinkMode,
    scrambling_code: u32,
    precomps: PrecomputedUmacPdus,
    /// Collect dltx traffic here that can't be sent this slot.
    /// Swapped back into the dltx_queues method at the end of the tick.
    dltx_next_slot_queue: Vec<DlSchedElem>,
    /// Four queues for scheduled downlink traffic, one per timeslot
    dltx_queues: [Vec<DlSchedElem>; 4],
    ulsched: [[TimeslotSchedule; MACSCHED_NUM_FRAMES]; 4],

    circuits: CircuitMgr,

    /// When true, the given timeslot is in call hangtime: keep circuit allocated but stop
    /// sending traffic-plane TCH blocks. Instead, transmit signalling-plane idle (Null PDUs)
    /// and signal UL usage as AssignedOnly so MS can request the floor.
    hangtime: [bool; 4],

    /// While true, keep decoding UL as traffic even if hangtime DL is on (preempt UL-watch).
    /// AACH DL still uses AssignedControl via hangtime; UL PHY stays Tp so voice reaches UMAC.
    force_ul_traffic_decode: [bool; 4],

    /// Per-timeslot set of SSIs whose RandomAccessAck was dropped by dl_drop_all_except_stolen.
    /// The next STCH built for a matching SSI should carry random_access_flag=true to properly
    /// acknowledge the random access per ETSI 21.4.3.1.
    pending_ra_acks: [Vec<u32>; 4],

    /// True if a MAC-RESOURCE PDU with a chan_alloc element has already been enqueued for ts1
    /// in the current frame. The second such PDU (e.g. DConnectAck MCCH) must be deferred to
    /// the next frame to avoid exceeding the 216-bit slot capacity (DConnect+DConnectAck=223 bits).
    mcch_chan_alloc_sent_this_frame: bool,

    /// Air interface encryption (class 2), when the cell runs it.
    cipher: Option<std::sync::Arc<crate::aie::cipher::CellCipher>>,
    /// A security class or key change saved at run time: from this downlink slot on, these
    /// broadcast PDUs and this cipher (EN 300 392-7 clause 4.5.5.6).
    next_air: Option<(TdmaTime, PrecomputedUmacPdus, Option<std::sync::Arc<crate::aie::cipher::CellCipher>>)>,
    /// Per timeslot: the traffic channel carries an encrypted call (set when its channel
    /// allocation is sent, cleared when the circuit closes).
    tch_encrypted: [bool; 4],
    tch_dl_address: [Option<TetraAddress>; 4],
    tch_ul_issi: [Option<u32>; 4],

    /// The MSs currently on a packet data channel. A PDCH is an assigned control channel with no
    /// circuit behind it, so nothing else tells the scheduler the slot is in use: while an MS is
    /// listed here its slot is advertised as assigned control in the AACH, and everything addressed
    /// to that MS goes out there instead of on the MCCH, which it is no longer listening to.
    pdch_ms: Vec<PdchMs>,
    /// MSs that left their packet data channel without SNDCP having sent them away, until the UMAC
    /// collects them.
    pdch_left: Vec<u32>,
    /// MSs whose packet data channel a call has made narrower, with the timeslots that are left,
    /// until the UMAC has told them.
    pdch_narrowed: Vec<(u32, [bool; 4])>,
    /// MSs that a call has driven from their packet data channel: the timeslot, and when
    pdch_evicted: Vec<(u32, u8, TdmaTime)>,

    /// Per-timeslot rotating cursor for allocating usage markers to multi-slot
    /// uplink reservations. Wraps in the valid range [4, 62] (0 = unallocated,
    /// 1-3 reserved, 63 = common linearisation; per ETSI TS 100 392-2 §23.5.1).
    ///
    /// A multi-slot grant without a usage_marker leaves the MS unable to
    /// associate AACH slot signalling with its own reservation — empirically
    /// MS-side stacks (MXP600 etc.) abandon the burst after the first slot and
    /// fall back to repeated random access, which never completes a
    /// fragmented MM PDU (e.g. ULocationUpdate when re-entering coverage).
    /// Issuing a real marker fixes that.
    next_usage_marker: [u8; 4],
}

#[derive(Debug)]
pub enum DlSchedElem {
    /// A SYSINFO or neighboring cells info block. The integer determines which of the precomputed blocks to use (SYSINFO1, SYSINFO2, NEIGHBORING_CELLS
    Broadcast(Todo),

    /// A received MAC-ACCESS PDU still has to be acknowledged
    RandomAccessAck(TetraAddress),

    /// Acknowledgement of a random access on an assigned channel (TS 100 392-2 clauses 23.5.1.4.8
    /// and 23.5.1.4.12). It goes out in the MAC-RESOURCE that carries the grant, or in a MAC-RESOURCE
    /// of its own when the access asked for no capacity (queued in hangtime only); when it is
    /// dropped as the downlink goes back to traffic mode it is dropped for good, so it can never
    /// end up on a later, unrelated stolen PDU to the same radio.
    GrantRandomAccessAck(TetraAddress),

    /// A slotgrant response, which has to be transmitted with high priority or the delay numbers will be off.
    /// ssi, BasicSlotgrant, and an optional usage_marker are provided. When the grant covers >1 slot the
    /// scheduler allocates a usage marker so AACH and the MacResource ACK can identify the reservation
    /// (per ETSI TS 100 392-2 §21.4.3.2 and §23.5.1); single-slot grants don't need one.
    Grant(TetraAddress, BasicSlotgrant, Option<u8>),

    /// A MAC-RESOURCE PDU. May be split into fragments upon processing, in which case a FragBuf will be inserted after processing the resource.
    Resource(MacResource, BitBuffer, Option<TxReporter>),

    /// A FragBuf containing remaining non-transmitted information after a MAC-RESOURCE start has been transmitted
    FragBuf(BsFragger),

    /// Pre-built STCH block for FACCH/stealing a half-slot from traffic channel.
    /// Contains MAC-U-SIGNAL (3 bits) + TM-SDU = 124 type1 bits.
    /// Delivers time-critical signaling (D-TX CEASED, D-TX GRANTED) per EN 300 392-2, clause 23.5.
    /// The optional second block steals the second half slot too (clause 23.8.4.2.1): it then
    /// holds the MAC-END of a message fragmented over the two halves of the slot.
    Stealing(StchItem),
}

impl DlSchedElem {
    /// True for signalling addressed individually to `ssi`.
    fn is_signalling_for(&self, ssi: u32) -> bool {
        let addr = match self {
            Self::Resource(pdu, ..) => pdu.addr,
            Self::FragBuf(fragger) => fragger.addr(),
            Self::Grant(addr, ..) | Self::RandomAccessAck(addr) | Self::GrantRandomAccessAck(addr) => Some(*addr),
            Self::Broadcast(_) | Self::Stealing(_) => None,
        };
        addr.is_some_and(|a| a.ssi == ssi && a.ssi_type != SsiType::Gssi)
    }
}

impl DlSchedElem {
    fn is_for_group(&self) -> bool {
        let addr = match self {
            Self::Resource(pdu, ..) => pdu.addr,
            Self::FragBuf(fragger) => fragger.addr(),
            _ => None,
        };
        addr.is_some_and(|a| a.ssi_type == SsiType::Gssi)
    }
}

/// What a FACCH/stealing entry carries.
#[derive(Debug)]
pub enum StchItem {
    /// Clear STCH block(s), built when queued.
    Ready(BitBuffer, Option<BitBuffer>, Option<TxReporter>),
    /// An encrypted PDU, kept structured until the downlink slot it goes out in is known: the
    /// key stream depends on that slot (TS 100 392-7 clause 6.4.1, table 6.4: STCH KSS(0 to 123),
    /// a second stolen half slot KSS(216 to 339)) and the address is replaced by its ESI.
    Ciphered {
        pdu: MacResource,
        sdu: BitBuffer,
        chan_alloc: Option<ChanAllocElement>,
        tx_reporter: Option<TxReporter>,
    },
}

/// Builds the downlink STCH block(s) for one stolen slot (TS 100 392-2 clause 23.8.4.2.1):
/// a MAC-RESOURCE in the first half slot, or, when the PDU does not fit there, a MAC-RESOURCE
/// with "Length indication" 111111 (second half slot stolen, start of fragmentation) and the
/// final fragment in a MAC-END in the second half slot. A channel allocation goes in the
/// MAC-END when the message is fragmented (clause 23.5.4.1). Returns None when the PDU does
/// not fit one slot, since fragmentation on the STCH is only permitted within one slot
/// (clause 23.4.2.1.7).
///
/// With `cipher` (the cell cipher and the key stream of the slot it goes out in) the PDU is sent
/// encrypted (TS 100 392-7): the address becomes its ESI (clause 4.2.6), the encryption mode is
/// set, and in the MAC-RESOURCE and the MAC-END everything after the channel allocation flag is
/// XORed with the key stream (clause 6.7.1.2), from KSS(0) in the first half slot and KSS(216)
/// in the second (clause 6.4.1, table 6.4 "STCH+STCH"). Fill bits stay clear (clause 6.4.0).
/// Encrypted and clear blocks have the same length.
pub fn build_stch(
    mac_pdu: MacResource,
    sdu: &mut BitBuffer,
    chan_alloc: Option<ChanAllocElement>,
    cipher: Option<(&crate::aie::cipher::CellCipher, &crate::aie::cipher::Kss)>,
) -> Option<(BitBuffer, Option<BitBuffer>)> {
    const STCH_CAP: usize = 124;
    let sdu_len = sdu.get_len();
    let ca_len = chan_alloc.as_ref().map_or(0, |ca| ca.compute_len());

    let mut mac_pdu = mac_pdu;
    if let Some((c, _)) = cipher {
        if let Some(addr) = mac_pdu.addr.as_mut()
            && matches!(addr.ssi_type, SsiType::Ssi | SsiType::Issi | SsiType::Gssi)
        {
            addr.ssi = c.esi(addr.ssi);
        }
        mac_pdu.encryption_mode = c.encryption_mode();
    }
    let encrypt = |block: &mut BitBuffer, start: usize, len: usize, kss_offset: usize| {
        if let Some((_, kss)) = cipher {
            kss.apply(block, start, len, kss_offset);
        }
    };

    let mut single = mac_pdu.clone();
    single.chan_alloc_element = chan_alloc.clone();
    let single_len = single.compute_header_len() + sdu_len;
    if single_len.div_ceil(8) * 8 <= STCH_CAP {
        let num_fill_bits = single.update_len_and_fill_ind(sdu_len);
        let hdr_len = single.compute_header_len();
        let mut block = BitBuffer::new(STCH_CAP);
        single.to_bitbuf(&mut block);
        sdu.seek(0);
        block.copy_bits(sdu, sdu_len);
        encrypt(&mut block, hdr_len - ca_len, ca_len + sdu_len, 0);
        fillbits::addition::write(&mut block, Some(num_fill_bits));
        return Some((block, None));
    }

    let mut first = mac_pdu;
    first.chan_alloc_element = None;
    first.length_ind = 0b111111;
    let first_hdr = first.compute_header_len();
    if first_hdr >= STCH_CAP || sdu_len < 2 {
        return None;
    }
    // Keep at least one bit for the final fragment
    let first_bits = (STCH_CAP - first_hdr).min(sdu_len - 1);
    let rest = sdu_len - first_bits;
    let end_hdr = 2 + 1 + 1 + 1 + 6 + 1 + 1 + ca_len;
    let end_len = end_hdr + rest;
    let end_len_bytes = end_len.div_ceil(8);
    if end_len_bytes * 8 > STCH_CAP {
        return None;
    }

    first.fill_bits = first_hdr + first_bits < STCH_CAP;
    let mut block1 = BitBuffer::new(STCH_CAP);
    first.to_bitbuf(&mut block1);
    sdu.seek(0);
    block1.copy_bits(sdu, first_bits);
    encrypt(&mut block1, first_hdr, first_bits, 0);
    fillbits::addition::write(&mut block1, None);

    let num_fill_bits = end_len_bytes * 8 - end_len;
    let end = MacEndDl {
        fill_bits: num_fill_bits > 0,
        pos_of_grant: 0,
        length_ind: end_len_bytes as u8,
        slot_granting_element: None,
        chan_alloc_element: chan_alloc,
    };
    let mut block2 = BitBuffer::new(STCH_CAP);
    end.to_bitbuf(&mut block2);
    block2.copy_bits(sdu, rest);
    encrypt(&mut block2, end_hdr - ca_len, ca_len + rest, crate::aie::cipher::SECOND_HALF_SLOT_KSS_OFFSET);
    fillbits::addition::write(&mut block2, Some(num_fill_bits));
    Some((block1, Some(block2)))
}

const EMPTY_SCHED_ELEM: TimeslotSchedule = TimeslotSchedule {
    ul1: None,
    ul2: None,
    usage_marker: None,
    // dl: None,
};
const EMPTY_SCHED_CHANNEL: [TimeslotSchedule; MACSCHED_NUM_FRAMES] = [EMPTY_SCHED_ELEM; MACSCHED_NUM_FRAMES];
const EMPTY_SCHED: [[TimeslotSchedule; MACSCHED_NUM_FRAMES]; 4] = [EMPTY_SCHED_CHANNEL; 4];

/// The SYSINFO "hyperframe / cipher key" field of slot `ts`: the hyperframe number, or on a class 2
/// cell the SCK-VN in one multiframe out of four (TS 100 392-7 clause 6.3.2.0a: the hyperframe
/// part of the IV is broadcast in turn with the SCK-VN; TS 100 392-2 Table 21.65).
fn sysinfo_key_field(cipher: Option<&crate::aie::cipher::CellCipher>, ts: TdmaTime) -> (Option<u16>, Option<u16>) {
    match cipher {
        Some(c) if ts.m % 4 == 0 => (None, Some(c.sck_vn())),
        _ => (Some(ts.h), None),
    }
}

impl BsChannelScheduler {
    pub fn new(scrambling_code: u32, precomps: PrecomputedUmacPdus) -> Self {
        let carrier_num = precomps.mac_sysinfo1.main_carrier;
        BsChannelScheduler {
            cur_dltime: TdmaTime { t: 0, f: 0, m: 0, h: 0 }, // Intentionally invalid, updated in tick function
            dl_built_this_tick: false,
            carrier_num,
            downlink_mode: CarrierDownlinkMode::PrimaryMcch,
            scrambling_code,
            precomps,
            dltx_next_slot_queue: Vec::new(),
            dltx_queues: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            ulsched: EMPTY_SCHED,
            circuits: CircuitMgr::new(),
            hangtime: [false, false, false, false],
            force_ul_traffic_decode: [false, false, false, false],
            pending_ra_acks: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            mcch_chan_alloc_sent_this_frame: false,
            cipher: None,
            next_air: None,
            tch_encrypted: [false; 4],
            pdch_ms: Vec::new(),
            pdch_left: Vec::new(),
            pdch_narrowed: Vec::new(),
            pdch_evicted: Vec::new(),
            tch_dl_address: [None; 4],
            tch_ul_issi: [None; 4],
            // Start each timeslot's marker cursor at 4 (first valid value).
            next_usage_marker: [4, 4, 4, 4],
        }
    }

    pub fn set_carrier_num(&mut self, carrier_num: u16) {
        self.carrier_num = carrier_num;
    }

    pub fn set_cipher(&mut self, cipher: Option<std::sync::Arc<crate::aie::cipher::CellCipher>>) {
        self.cipher = cipher;
    }

    /// From downlink slot `at` on, broadcast `precomps` and encrypt with `cipher` (a security
    /// class or key change announced with D-CK CHANGE DEMAND; SYSINFO follows on the same slot,
    /// EN 300 392-7 clause 4.5.5.6). `None` withdraws a planned change.
    pub fn set_next_air(&mut self, next: Option<(TdmaTime, PrecomputedUmacPdus, Option<std::sync::Arc<crate::aie::cipher::CellCipher>>)>) {
        self.next_air = next;
    }

    /// Take a planned security change once the downlink reaches its slot.
    fn switch_air_at(&mut self, ts: TdmaTime) {
        if !self.next_air.as_ref().is_some_and(|(at, _, _)| ts.diff(*at) >= 0) {
            return;
        }
        let Some((_, precomps, cipher)) = self.next_air.take() else { return };
        self.set_precomps(precomps);
        if cipher.is_none() {
            // Class 1 from here: no traffic channel is encrypted any more.
            self.tch_encrypted = [false; 4];
        }
        self.cipher = cipher;
    }

    /// Marks the traffic channel on `ts` as carrying an encrypted (or clear) call.
    pub fn set_tch_encrypted(&mut self, ts: u8, encrypted: bool) {
        if let Some(slot) = self.tch_encrypted.get_mut(ts as usize - 1) {
            *slot = encrypted && self.cipher.is_some();
            if !encrypted {
                self.tch_dl_address[ts as usize - 1] = None;
                self.tch_ul_issi[ts as usize - 1] = None;
            }
        }
    }

    pub fn set_tch_address(&mut self, ts: u8, addr: TetraAddress) {
        if !(1..=4).contains(&ts) { return; }
        let i = ts as usize - 1;
        // Individual D-CONNECT to the talker must not replace an existing group DL.
        if !self.tch_dl_address[i].is_some_and(|a| a.ssi_type == tetra_core::SsiType::Gssi)
            || addr.ssi_type == tetra_core::SsiType::Gssi {
            self.tch_dl_address[i] = Some(addr);
        }
        if matches!(addr.ssi_type, tetra_core::SsiType::Issi | tetra_core::SsiType::Ssi) {
            self.tch_ul_issi[i] = Some(addr.ssi);
        }
    }

    pub fn set_tch_speaker(&mut self, ts: u8, issi: Option<u32>) {
        if (1..=4).contains(&ts) { self.tch_ul_issi[ts as usize - 1] = issi; }
    }

    /// The radio transmitting on traffic timeslot `ts`, if a local one is.
    pub fn tch_speaker(&self, ts: u8) -> Option<u32> {
        if (1..=4).contains(&ts) { self.tch_ul_issi[ts as usize - 1] } else { None }
    }

    pub fn tch_is_encrypted(&self, ts: u8) -> bool {
        (1..=4).contains(&ts) && self.tch_encrypted[ts as usize - 1]
    }

    /// The speech key stream of `ts` at `t` in codec order, when that traffic channel is encrypted.
    pub fn tch_kss(&self, ts: u8, t: TdmaTime, uplink: bool) -> Option<[u8; 274]> {
        if !(1..=4).contains(&ts) { return None; }
        let cipher = self.cipher.as_ref()?;
        if !self.tch_encrypted.get(ts as usize - 1).copied().unwrap_or(false) {
            return None;
        }
        let kss = if cipher.is_class3() {
            let addr = if uplink { TetraAddress::issi(self.tch_ul_issi[ts as usize - 1]?) }
                else { self.tch_dl_address[ts as usize - 1]? };
            cipher.kss_for(self.carrier_num, t, uplink, addr)?
        } else { cipher.kss(self.carrier_num, t, uplink) };
        Some(crate::aie::cipher::tch_s_kss_codec_order(&kss))
    }

    pub fn set_downlink_mode(&mut self, downlink_mode: CarrierDownlinkMode) {
        self.downlink_mode = downlink_mode;
    }

    pub fn carrier_num(&self) -> u16 {
        self.carrier_num
    }

    pub fn allow_mcch(&self) -> bool {
        self.downlink_mode.allow_mcch()
    }

    pub fn allow_common_control_aach(&self) -> bool {
        self.downlink_mode.allow_common_control_aach()
    }

    /// The common-control AACH marks TS1 as MCCH only in primary mode.
    pub fn mcch_timeslot(&self) -> Option<u8> {
        self.allow_common_control_aach().then_some(1)
    }

    /// True if the timeslot can serve as a packet data channel right now: never TS1 (the MCCH),
    /// never on a carrier without an MCCH, and never a slot that carries a circuit.
    pub fn pdch_available(&self, ts: u8) -> bool {
        (2..=4).contains(&ts)
            && self.allow_mcch()
            && !self.circuits.is_active(Direction::Dl, self.carrier_num, ts)
            && !self.circuits.is_active(Direction::Ul, self.carrier_num, ts)
    }

    /// Record that an MS is being sent to the packet data channel on `ts`. For an MS that is listed
    /// there already (its allocation is repeated) this only restarts the hold.
    pub fn pdch_join(&mut self, ts: u8, ssi: u32) {
        let mut slots = [false; 4];
        if let Some(slot) = (ts as usize).checked_sub(1).and_then(|i| slots.get_mut(i)) {
            *slot = true;
        }
        self.pdch_join_slots(slots, ssi, Turnaround::default());
    }

    /// The same for a channel with one or more timeslots. The highest one carries everything; the
    /// others only take segments of the advanced link off it. An MS that is there already and gets
    /// other timeslots uses them as soon as its allocation has gone out.
    pub fn pdch_join_slots(&mut self, slots: [bool; 4], ssi: u32, turnaround: Turnaround) {
        let ts = slots.iter().rposition(|&set| set).map_or(0, |i| i as u8 + 1);
        if slots[0] || ts == 0 {
            tracing::warn!("BsChannelScheduler::pdch_join: invalid timeslots {:?}", slots);
            return;
        }
        if let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi && m.ts == ts && m.stay == PdchStay::OnChannel) {
            m.frames_left = PDCH_HOLD_FRAMES;
            m.turnaround = turnaround;
            m.next_slots = (m.slots != slots).then_some(slots);
            return;
        }
        self.pdch_ms.retain(|m| m.ssi != ssi);
        self.pdch_ms.push(PdchMs {
            ssi,
            ts,
            slots,
            next_slots: None,
            uninformed: false,
            turnaround,
            frames_left: PDCH_HOLD_FRAMES,
            sent_at: None,
            stay: PdchStay::OnChannel,
            asks: None,
        });
        match slots.iter().filter(|&&set| set).count() {
            1 => tracing::info!("BsChannelScheduler: ISSI {} on packet data channel ts {}", ssi, ts),
            n => tracing::info!("BsChannelScheduler: ISSI {} on packet data channel ts {} with {} timeslots", ssi, ts, n),
        }
    }

    /// The MSs whose packet data channel has lost timeslots to a call, with the timeslots that are
    /// left, since the last call.
    pub fn take_pdch_narrowed(&mut self) -> Vec<(u32, [bool; 4])> {
        std::mem::take(&mut self.pdch_narrowed)
    }

    /// The MSs on a packet data channel with several timeslots, and how many
    pub fn pdch_widths(&self) -> impl Iterator<Item = (u32, u8)> + '_ {
        self.pdch_ms
            .iter()
            .filter(|m| m.stay == PdchStay::OnChannel)
            .map(|m| (m.ssi, m.slots.iter().filter(|&&set| set).count() as u8))
            .filter(|&(_, width)| width > 1)
    }

    /// Queues a PDU for an MS on a packet data channel ahead of everything else there
    pub fn pdch_enqueue_first(&mut self, ssi: u32, pdu: MacResource) {
        if let Some(ts) = self.pdch_of(ssi) {
            self.dltx_queues[ts as usize - 1].insert(0, DlSchedElem::Resource(pdu, BitBuffer::new(0), None));
        }
    }

    /// The MSs on a packet data channel, and the timeslot everything for each is queued on
    pub fn pdch_members(&self) -> impl Iterator<Item = (u32, u8)> + '_ {
        self.pdch_ms.iter().filter(|m| m.stay == PdchStay::OnChannel).map(|m| (m.ssi, m.ts))
    }

    /// Queues a group addressed PDU on a packet data channel, ahead of the packet data there but
    /// behind a message that is being fragmented: no other may start in between (TS 100 392-2 clause
    /// 23.4.2.1.1).
    pub fn pdch_enqueue_group(&mut self, ts: u8, pdu: MacResource, sdu: BitBuffer) {
        let queue = &mut self.dltx_queues[ts as usize - 1];
        let at = queue.iter().rposition(|elem| matches!(elem, DlSchedElem::FragBuf(_))).map_or(0, |i| i + 1);
        queue.insert(at, DlSchedElem::Resource(pdu, sdu, None));
    }

    /// SNDCP has sent an MS away from its packet data channel. Call it after queueing the PDU that
    /// says so.
    pub fn pdch_leave(&mut self, ssi: u32) {
        if let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi && m.stay == PdchStay::OnChannel) {
            m.stay = PdchStay::Leaving;
            m.frames_left = PDCH_MEMORY_FRAMES;
            tracing::info!("BsChannelScheduler: ISSI {} released from its packet data channel ts {}", ssi, m.ts);
        }
    }

    /// An MS has left its packet data channel by itself, or for a call. SNDCP hears about it through
    /// [`Self::take_pdch_left`].
    pub fn pdch_lost(&mut self, ssi: u32, why: &str) {
        if let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi && m.stay == PdchStay::OnChannel) {
            m.stay = PdchStay::Leaving;
            m.frames_left = PDCH_MEMORY_FRAMES;
            tracing::info!("BsChannelScheduler: ISSI {} left its packet data channel ts {} ({})", ssi, m.ts, why);
            self.pdch_left.push(ssi);
        }
    }

    /// The MSs that have left their packet data channel, without SNDCP having sent them away, since
    /// the last call.
    pub fn take_pdch_left(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.pdch_left)
    }

    /// The packet data channel timeslot an MS is on, if any.
    pub fn pdch_of(&self, ssi: u32) -> Option<u8> {
        self.pdch_ms
            .iter()
            .find(|m| m.ssi == ssi && m.stay == PdchStay::OnChannel)
            .map(|m| m.ts)
    }

    /// True while at least one MS is on a packet data channel on this timeslot.
    pub fn is_pdch(&self, ts: u8) -> bool {
        (1..=4).contains(&ts) && self.pdch_ms.iter().any(|m| m.occupies(ts) && m.stay != PdchStay::Released)
    }

    /// An uplink PDU from `ssi` was received in the slot `at`. On its packet data channel it
    /// restarts the MS's hold. A random access on another slot, later than its channel allocation,
    /// shows that the MS is on common control: it did not get the allocation, or it has gone back by
    /// itself (TS 100 392-2 clause 23.5.6.1). Reserved access on another slot shows nothing, it uses
    /// a subslot granted before the move (clause 23.5.4.3.1 b). An MS that was released and still
    /// uses random access on the channel has not heard that, and is on it again.
    pub fn pdch_note_uplink(&mut self, at: TdmaTime, ssi: u32, random_access: bool) {
        let in_use = self.is_pdch(at.t);
        let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi) else {
            return;
        };
        let on_channel = m.sends_on(at.t);
        match m.stay {
            PdchStay::OnChannel if on_channel => m.frames_left = PDCH_HOLD_FRAMES,
            PdchStay::OnChannel if random_access && m.sent_at.is_some_and(|sent_at| at.diff(sent_at) > 0) => {
                self.pdch_lost(ssi, "heard on common control");
            }
            PdchStay::Released if on_channel && in_use && random_access => {
                m.stay = PdchStay::OnChannel;
                m.frames_left = PDCH_HOLD_FRAMES;
                tracing::info!("BsChannelScheduler: ISSI {} is still on its packet data channel ts {}", ssi, m.ts);
            }
            _ => {}
        }
    }

    /// A circuit takes `ts` from packet data: the MSs there are on their way back to common control,
    /// and what is still queued for them on the slot cannot go out any more.
    fn pdch_give_up_timeslot(&mut self, ts: u8) {
        let was_pdch = self.is_pdch(ts);
        self.pdch_narrow(ts);
        if was_pdch {
            let there: Vec<u32> = self.pdch_ms.iter().filter(|m| m.ts == ts).map(|m| m.ssi).collect();
            self.pdch_evicted
                .retain(|&(_, _, since)| self.cur_dltime.diff(since) <= PDCH_EVICTED_TIMESLOTS);
            for ssi in there {
                self.pdch_lost(ssi, "a call takes the timeslot");
                self.pdch_evicted.push((ssi, ts, self.cur_dltime));
            }
            self.dl_drop_all_except_stolen(ts);
        }
        self.pdch_ms.retain(|m| m.ts != ts);
    }

    /// A circuit takes `ts` from the packet data channels that have other timeslots as well. The MSs
    /// stay on those: a "Replace" allocation on the channel decreases its number of slots (TS 100
    /// 392-2 clause 23.5.4.2.1 a). An allocation still in a queue must not name the slot any more.
    fn pdch_narrow(&mut self, ts: u8) {
        let index = ts as usize - 1;
        let mut narrowed = Vec::new();
        for m in self.pdch_ms.iter_mut().filter(|m| m.ts != ts && m.occupies(ts)) {
            let had = m.is_on(ts);
            m.slots[index] = false;
            // It keeps the grants it has until the allocation has gone out, because so does the MS
            let slots = m.next_slots.get_or_insert(m.slots);
            slots[index] = false;
            let slots = *slots;
            for elem in self.dltx_queues.iter_mut().flatten() {
                if let DlSchedElem::Resource(pdu, ..) = elem
                    && pdu.usage_marker.is_none()
                    && pdu.addr.is_some_and(|a| a.ssi == m.ssi && a.ssi_type != SsiType::Gssi)
                    && let Some(alloc) = &mut pdu.chan_alloc_element
                    && alloc.alloc_type == ChanAllocType::Replace
                {
                    alloc.ts_assigned[index] = false;
                }
            }
            if had && m.stay == PdchStay::OnChannel {
                m.uninformed = true;
                narrowed.push((m.ssi, slots));
            }
        }
        for (ssi, slots) in narrowed {
            tracing::info!("BsChannelScheduler: a call takes ts {} from the packet data channel of ISSI {}", ts, ssi);
            self.pdch_narrowed.retain(|&(other, _)| other != ssi);
            self.pdch_narrowed.push((ssi, slots));
        }
    }

    /// A PDU with a channel allocation for `ssi` has gone out completely in the slot `at`.
    fn pdch_allocation_sent(&mut self, ssi: u32, at: TdmaTime) {
        let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi && m.stay == PdchStay::OnChannel) else {
            return;
        };
        m.sent_at.get_or_insert(at);
        m.uninformed = false;
        if let Some(slots) = m.next_slots.take() {
            tracing::info!("BsChannelScheduler: ISSI {} has the timeslots {:?} on its packet data channel", ssi, slots);
            m.slots = slots;
            // Its grants were counted on the slots it had
            self.ul_take_back_all_slots(ssi);
        }
    }

    /// Whether an MS can receive the downlink slot `at` of its packet data channel. While it uses a
    /// slot granted to it, or changes over to or from that, an MS without frequency full duplex
    /// cannot, and nothing should be sent to it then (TS 100 392-2 clause 23.3.1.3 note 2). On a
    /// channel with one timeslot that never happens: an uplink slot is on air two slots after the
    /// downlink slot with its number.
    fn pdch_can_receive(&self, m: &PdchMs, at: TdmaTime) -> bool {
        let around: &[i32] = match m.turnaround {
            Turnaround::Duplex => &[],
            Turnaround::Fast => &[-2],
            Turnaround::Slow => &[-3, -2, -1],
        };
        !around.iter().map(|&offset| at.add_timeslots(offset)).any(|slot| {
            let sched = &self.ulsched[slot.t as usize - 1][self.ul_ts_to_sched_index(&slot)];
            sched.ul1 == Some(m.ssi) || sched.ul2 == Some(m.ssi)
        })
    }

    /// Chooses what may go out in the slot `ts` when packet data channels have several timeslots.
    /// Everything for an MS waits in the queue of its highest timeslot. From there the slots below
    /// take whole segments of the advanced link and answers to random access, nothing else, so that a
    /// fragmented message stays on one timeslot. What an MS cannot receive now is held back. Returns the timeslot whose queue
    /// that is and what was held back, for [`Self::pdch_put_back`].
    fn pdch_choose_for_slot(&mut self, ts: TdmaTime) -> Option<(usize, Vec<DlSchedElem>)> {
        // An MS that has not been told yet of its narrower channel still has grants on the wider one
        let several = |m: &PdchMs| m.slots.iter().filter(|&&set| set).count() > 1 || m.next_slots.is_some();
        let home = self.pdch_ms.iter().find(|m| m.is_on(ts.t) && several(m))?.ts;
        let queue = std::mem::take(&mut self.dltx_queues[home as usize - 1]);
        let mut chosen = Vec::new();
        let mut held = Vec::new();
        let ms_of = |elem: &DlSchedElem| self.pdch_ms.iter().find(|m| elem.is_signalling_for(m.ssi));
        let any_slot = |elem: &DlSchedElem| match elem {
            DlSchedElem::Resource(pdu, sdu, _) => pdu.chan_alloc_element.is_none() && is_al_data(sdu),
            DlSchedElem::RandomAccessAck(_) => true,
            _ => false,
        };
        // What is for a group waits until all of the channel can hear it
        let all_receive = self
            .pdch_ms
            .iter()
            .filter(|m| m.ts == home && m.stay == PdchStay::OnChannel)
            .all(|m| self.pdch_can_receive(m, ts));
        // The rest of a message that has to wait: no other may be fragmented in between (clause
        // 23.4.2.1.1), so nothing but whole segments goes out
        let interrupted = queue
            .iter()
            .any(|elem| match elem {
                DlSchedElem::FragBuf(_) if elem.is_for_group() => !all_receive,
                DlSchedElem::FragBuf(_) => ms_of(elem).is_some_and(|m| !self.pdch_can_receive(m, ts)),
                _ => false,
            });
        for elem in queue {
            let whole = any_slot(&elem);
            let now = match ms_of(&elem) {
                Some(m) if ts.t != home && !(m.is_on(ts.t) && whole) => false,
                Some(m) => self.pdch_can_receive(m, ts) && (whole || !interrupted),
                None => ts.t == home && !interrupted && (all_receive || !elem.is_for_group()),
            };
            if now {
                chosen.push(elem);
            } else {
                held.push(elem);
            }
        }
        self.dltx_queues[ts.t as usize - 1].extend(chosen);
        Some((home as usize - 1, held))
    }

    /// Puts what has not gone out back into the queue [`Self::pdch_choose_for_slot`] took it from,
    /// ahead of what was held back.
    fn pdch_put_back(&mut self, ts: TdmaTime, home: usize, held: Vec<DlSchedElem>) {
        let index = ts.t as usize - 1;
        let mut rest = std::mem::take(&mut self.dltx_queues[index]);
        if index != home {
            let (segments, own): (Vec<_>, Vec<_>) = rest
                .into_iter()
                .partition(|elem| self.pdch_ms.iter().any(|m| m.is_on(ts.t) && m.ts as usize - 1 == home && elem.is_signalling_for(m.ssi)));
            self.dltx_queues[index] = own;
            rest = segments;
        }
        rest.extend(held);
        // Something may have been queued there in the meantime
        rest.append(&mut self.dltx_queues[home]);
        self.dltx_queues[home] = rest;
    }

    /// Releases the MSs that have been told to leave the packet data channel on `ts` and have nothing
    /// queued there any more.
    fn pdch_release_leaving(&mut self, ts: u8) {
        let queue = &self.dltx_queues[ts as usize - 1];
        for m in self.pdch_ms.iter_mut().filter(|m| m.ts == ts && m.stay == PdchStay::Leaving) {
            if !queue.iter().any(|e| e.is_signalling_for(m.ssi)) {
                m.stay = PdchStay::Released;
            }
        }
    }

    /// Age the packet data channel holds by one frame, giving up MSs that have gone quiet.
    fn pdch_age_one_frame(&mut self) {
        for m in self.pdch_ms.iter_mut() {
            m.frames_left = m.frames_left.saturating_sub(1);
        }
        self.pdch_ms.retain(|m| m.frames_left > 0 || m.stay == PdchStay::OnChannel);
        let quiet: Vec<u32> = self.pdch_ms.iter().filter(|m| m.frames_left == 0).map(|m| m.ssi).collect();
        for ssi in quiet {
            self.pdch_lost(ssi, "idle");
        }
    }

    /// Enter/leave hangtime for an assigned traffic timeslot.
    pub fn set_hangtime(&mut self, ts: u8, active: bool) {
        if !(1..=4).contains(&ts) {
            tracing::warn!("BsChannelScheduler::set_hangtime: invalid ts {}", ts);
            return;
        }

        let idx = ts as usize - 1;
        self.hangtime[idx] = active;

        // When leaving hangtime, drain stale signaling items that can only be consumed
        // in signaling mode. Keep Stealing items — they carry D-TX GRANTED/CEASED
        // that still need FACCH delivery.
        if !active {
            self.dl_drop_all_except_stolen(ts);
        }

        tracing::info!(
            "BsChannelScheduler: hangtime {} for ts {}",
            if active { "ENABLED" } else { "DISABLED" },
            ts,
        );
    }

    pub fn is_hangtime(&self, ts: u8) -> bool {
        // Defensive bounds check: ts must be 1..=4. Without this, a caller
        // accidentally passing ts=0 would underflow `ts as usize - 1` to
        // usize::MAX and panic on the array index. set_hangtime already has
        // this guard; mirror it here. Credit to proxiboi69 in
        // MidnightBlueLabs/tetra-bluestation PR #85.
        if !(1..=4).contains(&ts) {
            tracing::warn!("BsChannelScheduler::is_hangtime: invalid ts {}", ts);
            return false;
        }
        self.hangtime[ts as usize - 1]
    }

    /// Keep UL PHY in traffic mode during DL hangtime (preempt UL watch).
    pub fn set_force_ul_traffic_decode(&mut self, ts: u8, active: bool) {
        if !(1..=4).contains(&ts) {
            tracing::warn!("BsChannelScheduler::set_force_ul_traffic_decode: invalid ts {}", ts);
            return;
        }
        self.force_ul_traffic_decode[ts as usize - 1] = active;
    }

    pub fn force_ul_traffic_decode(&self, ts: u8) -> bool {
        if !(1..=4).contains(&ts) {
            return false;
        }
        self.force_ul_traffic_decode[ts as usize - 1]
    }

    fn is_hangtime_effective(&self, ts: u8) -> bool {
        if !(1..=4).contains(&ts) {
            tracing::warn!("BsChannelScheduler::is_hangtime_effective: invalid ts {}", ts);
            return false;
        }
        let idx = ts as usize - 1;
        if !self.hangtime[idx] {
            return false;
        }
        // If a stealing block is still queued for this slot, keep traffic mode
        // so it can be delivered via FACCH.
        !self.has_pending_stealing(ts)
    }

    /// The assigned channel on `ts` is in signalling mode: its call is in hangtime (TS 100 392-2
    /// clause 19.4.4).
    pub fn in_signalling_mode(&self, ts: u8) -> bool {
        (1..=4).contains(&ts) && self.hangtime[ts as usize - 1]
    }

    /// A MAC-RESOURCE, or the rest of a fragmented one, is still queued for `ts`.
    pub fn has_pending_signalling(&self, ts: u8) -> bool {
        self.dltx_queues
            .get(ts as usize - 1)
            .map(|q| q.iter().any(|e| matches!(e, DlSchedElem::Resource(..) | DlSchedElem::FragBuf(..))))
            .unwrap_or(false)
    }

    /// Queues signalling for the radios on the assigned channel `ts` while it is in signalling
    /// mode.
    pub fn dl_enqueue_tma_on_assigned_channel(&mut self, ts: u8, pdu: MacResource, sdu: BitBuffer, tx_reporter: Option<TxReporter>) {
        self.dl_enqueue_tma_on_timeslots([ts, 0, 0, 0], pdu, sdu, tx_reporter);
    }

    pub fn has_pending_stealing(&self, ts: u8) -> bool {
        let slot = ts as usize - 1;
        self.dltx_queues
            .get(slot)
            .map(|q| q.iter().any(|e| matches!(e, DlSchedElem::Stealing(..))))
            .unwrap_or(false)
    }

    fn supports_assigned_traffic_ts(&self, ts: u8) -> bool {
        match ts {
            1 => self.downlink_mode.allow_assigned_traffic_ts1(),
            2..=4 => true,
            _ => false,
        }
    }

    pub fn can_deliver_stealing(&self, ts: u8) -> bool {
        self.supports_assigned_traffic_ts(ts) && self.circuits.is_active(Direction::Dl, self.carrier_num, ts)
    }

    fn generate_hangtime_idle_schf(&self) -> BitBuffer {
        // Full-slot SCH/F carrying a Null PDU (idle).
        let mut buf = BitBuffer::new(SCH_F_CAP);
        let pdu = MacResource::null_pdu();
        pdu.to_bitbuf(&mut buf);
        buf
    }

    /// New scrambling code after a live change of colour code or MCC/MNC. The SYNC/SYSINFO PDUs
    /// that carry them come from [`Self::set_precomps`].
    pub fn set_scrambling_code(&mut self, scrambling_code: u32) {
        self.scrambling_code = scrambling_code;
    }

    /// Replace the precomputed SYNC/SYSINFO PDUs after a live config reload. The time, hyperframe
    /// and key id fields are rewritten every tick; the system-wide-services flag is kept.
    pub fn set_precomps(&mut self, mut precomps: PrecomputedUmacPdus) {
        precomps.mle_sysinfo.bs_service_details.system_wide_services =
            self.precomps.mle_sysinfo.bs_service_details.system_wide_services;
        precomps.mac_sync.time = self.precomps.mac_sync.time;
        self.precomps = precomps;
    }

    /// Update the System Wide Services flag in the broadcast SYSINFO.
    pub fn set_system_wide_services_state(&mut self, enabled: bool) {
        if self.precomps.mle_sysinfo.bs_service_details.system_wide_services != enabled {
            self.precomps.mle_sysinfo.bs_service_details.system_wide_services = enabled;
            // Should already be signalled at SwMI interface level
            tracing::debug!(
                "BsChannelScheduler: system_wide_services {}",
                if enabled { "ENABLED" } else { "DISABLED" }
            );
        }
    }

    /// Fully wipe the schedule
    pub fn purge_schedule(&mut self) {
        self.dltx_queues = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        self.ulsched = EMPTY_SCHED;
    }

    /// Sets the current downlink time to the given TdmaTime
    /// Wipes the schedule, as it can no longer be guaranteed to be valid
    pub fn set_dl_time(&mut self, new_ts: TdmaTime) {
        self.cur_dltime = new_ts;
        self.dl_built_this_tick = false;
        self.purge_schedule();
    }

    pub fn ul_ts_to_sched_index(&self, ts: &TdmaTime) -> usize {
        let to_index = (ts.f as usize - 1) + ((ts.m as usize - 1) * 18) + (ts.h as usize * 18 * 60);
        to_index % MACSCHED_NUM_FRAMES
    }

    ///////// UPLINK GRANT PROCESSING /////////

    /// Finds a grant opportunity for uplink transmission
    /// If num_slots is 1, is_halfslot may specifiy whether only a half slot is needed
    /// Returns (opportunities_to_skip, Vec<timestamps_of_granted_slots>)
    /// Returns None if no suitable opportunity is found in the schedule
    pub fn ul_find_grant_opportunity(&self, t: u8, num_slots: usize, is_halfslot: bool) -> Option<(usize, Vec<TdmaTime>)> {
        // A granting delay of 0 means the uplink slot in the same TDMA frame as the downlink slot
        // that carries the grant (TS 100 392-2 clause 23.5.2.2.2). The grant goes out in the next
        // downlink slot of timeslot `t` that is not built yet, so the first opportunity is the
        // uplink slot of that frame, not of a frame whose downlink slot has already gone out.
        let ahead = MACSCHED_TX_AHEAD as i32 + if self.dl_built_this_tick { 1 } else { 0 };
        let first_opportunity = self.cur_dltime.add_timeslots(ahead).forward_to_timeslot(t);
        let mut grant_timeslots = Vec::with_capacity(num_slots);
        let mut opportunities_skipped = 0;

        assert!(!is_halfslot || num_slots == 1, "is_halfslot set for num_slots > 1");

        for dist in 0..MACSCHED_NUM_FRAMES - 1 {
            // let candidate_t = self.cur_ts.add_timeslots(dist as i32 * 4);
            // Base off of internal perception of time, convert to UL time
            // Below may crash someday, but I'd want to investigate that situation
            let candidate_t = first_opportunity.add_timeslots(dist as i32 * 4);
            assert!(
                candidate_t.t == first_opportunity.t,
                "ul_find_grant_opportunity: candidate_t.ts {} does not match requested ts {}. Please report this to developer. ",
                candidate_t.t,
                first_opportunity.t
            );

            tracing::debug!(
                "ul_find_grant_opportunity: considering candidate ul_ts {}, have {:?}",
                candidate_t,
                grant_timeslots
            );

            if candidate_t.f == 18 {
                // Skip frame 18 (mandatory CLCH, ACCESS-ASSIGN marks UL as CommonOnly, and timing
                // at the multiframe boundary causes grant delivery to fail). No grant goes out on
                // the downlink of frame 18 either, so as the first candidate it is not counted: the
                // grant then goes out in frame 1 and counts from there. Later, the MS counts it as
                // a delay opportunity, "including those slots in frame 18 that contain predefined
                // common linearization opportunities" (TS 100 392-2 clause 23.5.2.2.2), so it counts
                // as skipped and breaks a run of slots like a taken one.
                if dist > 0 {
                    opportunities_skipped += grant_timeslots.len() + 1;
                    grant_timeslots.clear();
                }
                continue;
            }

            let index = self.ul_ts_to_sched_index(&candidate_t);
            let elem = &self.ulsched[t as usize - 1][index];
            // tracing::debug!("ul_find_grant_opportunity: sched[{}] ts {}: {:?}", index, candidate_t, elem);
            if (elem.ul1.is_none() && elem.ul2.is_none()) || (is_halfslot && (elem.ul1.is_none() || elem.ul2.is_none())) {
                // Free UL slot, add this timeslot to result vec
                grant_timeslots.push(candidate_t);
                // continue;
            } else {
                // Something is here, clear our grant timeslots
                opportunities_skipped += grant_timeslots.len() + 1;
                grant_timeslots.clear();
            }

            // Check if done
            if grant_timeslots.len() == num_slots {
                return Some((opportunities_skipped, grant_timeslots));
            }
        }

        // If we get here, we did not find a suitable grant opportunity
        None
    }

    /// Reserves all slots designated in a grant option
    /// If only one halfslot is needed, returns 1 or 2 designating which slot was reserved
    pub fn ul_reserve_grant(&mut self, ssi: u32, grant_timestamps: Vec<TdmaTime>, is_halfslot: bool, usage_marker: Option<u8>) -> u8 {
        assert!(!grant_timestamps.is_empty());
        assert!(!is_halfslot || grant_timestamps.len() == 1);
        // let ts = grant_timestamps[0].t as usize;
        for ts in grant_timestamps {
            let index = self.ul_ts_to_sched_index(&ts);

            let elem: &mut TimeslotSchedule = &mut self.ulsched[ts.t as usize - 1][index];
            // Stamp the usage marker on the slot. AACH generation for this
            // slot will then emit Traffic(marker) per ETSI §23.5.2, which tells
            // the MS that holds the reservation it can transmit here.
            if let Some(m) = usage_marker {
                elem.usage_marker = Some(m);
            }
            if is_halfslot {
                if elem.ul1.is_none() {
                    elem.ul1 = Some(ssi);
                    return 1;
                } else {
                    assert!(elem.ul2.is_none(), "ul_reserve_grant: ul2 already set for ts {:?}, ssi {}", ts, ssi);
                    elem.ul2 = Some(ssi);
                    return 2;
                }
            } else {
                assert!(elem.ul1.is_none(), "ul_reserve_grant: ul1 already set for ts {:?}, ssi {}", ts, ssi);
                assert!(elem.ul2.is_none(), "ul_reserve_grant: ul2 already set for ts {:?}, ssi {}", ts, ssi);
                elem.ul1 = Some(ssi);
                elem.ul2 = Some(ssi);
            }
        }

        // Full slots reserved
        0
    }

    /// Tries to find a way to satisfy a granting request, and reserves the slots in the schedule.
    /// On success returns a `BasicSlotgrant` plus an optional `usage_marker`. The marker is
    /// `Some(m)` only when the grant covers more than one slot — single-slot grants don't need
    /// one. The marker is stored on each reserved `TimeslotSchedule` entry so AACH generation
    /// for those slots emits `Traffic(m)` and the MS can identify its reservation.
    pub fn ul_process_cap_req(
        &mut self,
        timeslot: u8,
        addr: TetraAddress,
        res_req: &ReservationRequirement,
    ) -> Option<(BasicSlotgrant, Option<u8>)> {
        let is_halfslot = res_req == &ReservationRequirement::Req1Subslot;
        let requested_cap = if is_halfslot { 1 } else { res_req.to_req_slotcount() };

        // Find a suitable grant opportunity
        let grant_op = self.ul_find_grant_opportunity(timeslot, requested_cap, is_halfslot);

        tracing::debug!(
            "ul_process_cap_req: addr {}, res_req {:?}, requested_cap {}, is_halfslot {}, grant_op: {:?}",
            addr,
            res_req,
            requested_cap,
            is_halfslot,
            grant_op
        );

        // If found, reserve the slots and return a BasicSlotgrant + optional usage_marker.
        if let Some((skips, grant_timestamps)) = grant_op {
            // Granting delay is a 4-bit field with valid N of 1..13 (EN 300 392-2 cl. 21.5.6):
            // 14/15 are reserved codes and >=16 truncates. Telling the MS a wrong transmit time
            // is worse than not granting, so defer -- the MS repeats its capacity request.
            if skips > MAX_GRANTING_DELAY_OPPORTUNITIES {
                tracing::warn!(
                    "ul_process_cap_req: grant for {} would need a granting delay of {} opportunities (max {}), deferring",
                    addr,
                    skips,
                    MAX_GRANTING_DELAY_OPPORTUNITIES
                );
                return None;
            }

            // For multi-slot full grants, allocate a usage marker. We do this
            // BEFORE reserving so the marker can be embedded in the schedule.
            // Single-slot or half-slot grants don't need a marker — the MS
            // either has nothing to fragment (subslot) or completes the burst
            // in the one slot (single full slot). On a packet data channel the
            // AACH marks the slots as reserved instead (clause 23.5.2.2.7).
            let usage_marker = if !is_halfslot && requested_cap >= 2 && !self.is_pdch(timeslot) {
                Some(self.alloc_usage_marker(timeslot))
            } else {
                None
            };

            // Reserve the target granting opportunity. Get subslot (only relevant for halfslot reservation)
            let subslot = self.ul_reserve_grant(addr.ssi, grant_timestamps, is_halfslot, usage_marker);

            // tracing::info!("After grant:")
            // self.dump_ul_schedule_full(false);

            // Build BasicSlotgrant response element
            let cap_alloc = if res_req == &ReservationRequirement::Req1Subslot {
                match subslot {
                    1 => BasicSlotgrantCapAlloc::FirstSubslotGranted,
                    2 => BasicSlotgrantCapAlloc::SecondSubslotGranted,
                    _ => unreachable!("ul_process_cap_req: subslot must be 1 or 2, got {}", subslot),
                }
            } else {
                BasicSlotgrantCapAlloc::from_req_slotcount(requested_cap)
            };
            let grant_delay = if skips == 0 {
                BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity
            } else {
                BasicSlotgrantGrantingDelay::DelayNOpportunities(skips as u8)
            };
            Some((
                BasicSlotgrant {
                    capacity_allocation: cap_alloc,
                    granting_delay: grant_delay,
                },
                usage_marker,
            ))
        } else {
            tracing::warn!(
                "ul_process_cap_req: no suitable grant opportunity found for addr {}, res_req {:?}",
                addr,
                res_req
            );
            None
        }
    }

    /// Takes note of what an uplink block received in the slot `at` says about capacity: its
    /// reservation requirement, or that it has none. Returns false if the sender has nothing to do
    /// with a packet data channel there; its requirement is then for [`Self::ul_process_cap_req`]. On
    /// a packet data channel it is answered when the next downlink slot is built, see
    /// [`Self::pdch_grant_capacity`]. An MS that has been told to leave gets nothing more.
    pub fn pdch_note_capacity(
        &mut self,
        at: TdmaTime,
        addr: TetraAddress,
        requirement: Option<ReservationRequirement>,
        fragmented: bool,
        random_access: bool,
    ) -> bool {
        let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == addr.ssi && m.sends_on(at.t)) else {
            // One that has not noticed yet that its channel is gone: a grant would take uplink slots
            // from the call, and could not go out there anyway
            return self
                .pdch_evicted
                .iter()
                .any(|&(ssi, ts, since)| ssi == addr.ssi && ts == at.t && at.diff(since) <= PDCH_EVICTED_TIMESLOTS);
        };
        m.asks = Some(match requirement {
            Some(requirement) => PdchAsks::Capacity {
                addr,
                requirement,
                fragmented,
                random_access,
            },
            None => PdchAsks::Nothing,
        });
        true
    }

    /// Answers what the MSs on a packet data channel asked for, with grants that go out in the
    /// downlink slot `ts`, which is about to be built. A grant is counted from the slot it goes out
    /// in, so it is only given if there is room for it there; the others wait for the next frame.
    ///
    /// An MS sends one advanced link segment per slot and says in each how much it still has to
    /// send in total, "irrespective of whether or not the MS has already been granted some future
    /// slots" (TS 100 392-2 clause 23.5.2.1 note 1). So the slots it still has are counted, and it
    /// gets the run of slots that starts first, even if that is less than it needs.
    fn pdch_grant_capacity(&mut self, ts: TdmaTime) {
        if ts.f == 18 {
            return;
        }
        let asking: Vec<(u32, PdchAsks)> = self
            .pdch_ms
            .iter()
            .filter(|m| m.is_on(ts.t) && m.stay == PdchStay::OnChannel && !m.uninformed && self.pdch_can_receive(m, ts))
            .filter_map(|m| m.asks.map(|asks| (m.ssi, asks)))
            .collect();
        // What an MS had when it went back to random access is taken back once. If it has to wait for
        // an answer, it keeps what it is given in the meantime.
        for m in self.pdch_ms.iter_mut().filter(|m| asking.iter().any(|&(ssi, _)| ssi == m.ssi)) {
            if let Some(PdchAsks::Capacity { random_access, .. }) = &mut m.asks {
                *random_access = false;
            }
        }

        let mut room = SCH_F_CAP;
        // A slot has room for one encrypted PDU (TS 100 392-7 clause 6.4.2.2)
        let mut encrypted = false;
        let mut granting = Vec::new();
        for (ssi, asks) in asking {
            let answered = match asks {
                PdchAsks::Nothing => {
                    self.ul_take_back_slots(ts, ssi);
                    true
                }
                PdchAsks::Capacity {
                    addr,
                    requirement,
                    fragmented,
                    random_access,
                } => {
                    if random_access {
                        self.ul_take_back_slots(ts, ssi);
                    }
                    let has = self.ul_slots_still_granted(ts, ssi);
                    let needs = match requirement {
                        ReservationRequirement::Req1Subslot => 1,
                        _ => requirement.to_req_slotcount(),
                    };
                    let several = self.pdch_ms.iter().any(|m| m.ssi == ssi && m.slots.iter().filter(|&&set| set).count() > 1);
                    let most = if several { PDCH_MAX_GRANT_MULTI_SLOT } else { PDCH_MAX_GRANT_SLOTS };
                    let wanted = if fragmented { needs } else { needs.saturating_sub(has).min(most) };
                    if wanted == 0 || (has > 1 && !fragmented) {
                        tracing::debug!("pdch_grant_capacity: {} asks for {:?} and still has {} slots", addr, requirement, has);
                        true
                    } else {
                        // The grant goes into the MS's next PDU, if both fit in what is left of the slot
                        let queue = &self.dltx_queues[ts.t as usize - 1];
                        let next = queue.iter().position(|e| matches!(e, DlSchedElem::Resource(pdu, ..) if pdu.addr.is_some_and(|a| a.ssi == ssi)));
                        let with_next = next.and_then(|i| match &queue[i] {
                            DlSchedElem::Resource(pdu, sdu, _) if !(encrypted && pdu.encryption_mode != 0) => {
                                Some((i, pdu.compute_header_len() + SLOT_GRANT_LEN + sdu.get_len_remaining()))
                            }
                            _ => None,
                        });
                        let (carrier, len) = match with_next.filter(|&(_, len)| len <= room) {
                            Some((i, len)) => (Some(i), len),
                            None => (None, Self::dl_make_minimal_resource(&addr, None, false).compute_header_len() + SLOT_GRANT_LEN),
                        };
                        let grant = if len <= room { self.pdch_grant(ts, addr, requirement, wanted, fragmented) } else { None };
                        match grant {
                            Some(grant) => {
                                tracing::debug!("pdch_grant_capacity: {} asks for {:?}, has {}, gets {:?}", addr, requirement, has, grant);
                                let mut elem = match carrier {
                                    Some(i) => self.dltx_queues[ts.t as usize - 1].remove(i),
                                    None => DlSchedElem::Resource(Self::dl_make_minimal_resource(&addr, None, false), BitBuffer::new(0), None),
                                };
                                if let DlSchedElem::Resource(pdu, ..) = &mut elem {
                                    pdu.slot_granting_element = Some(grant);
                                    encrypted |= pdu.encryption_mode != 0;
                                }
                                granting.push(elem);
                                room = room.saturating_sub(len.div_ceil(8) * 8);
                                true
                            }
                            None => false,
                        }
                    }
                }
            };
            if answered && let Some(m) = self.pdch_ms.iter_mut().find(|m| m.ssi == ssi) {
                m.asks = None;
            }
        }
        self.dltx_queues[ts.t as usize - 1].splice(0..0, granting);
    }

    /// Reserves up to `wanted` uplink slots on a packet data channel and returns the grant for them,
    /// which has to go out in the downlink slot `ts`. None if there are none within reach.
    fn pdch_grant(
        &mut self,
        ts: TdmaTime,
        addr: TetraAddress,
        requirement: ReservationRequirement,
        wanted: usize,
        in_full: bool,
    ) -> Option<BasicSlotgrant> {
        let (delay, slots, subslot) = if requirement == ReservationRequirement::Req1Subslot {
            let (delay, slot) = self.pdch_find_subslot(ts, addr.ssi, MAX_GRANTING_DELAY_OPPORTUNITIES)?;
            (delay, vec![slot], true)
        } else {
            let (delay, slots) = self.pdch_find_slots(ts, addr.ssi, wanted, in_full)?;
            (delay, slots, false)
        };
        Some(self.pdch_reserve(addr.ssi, delay, slots, subslot))
    }

    /// Reserves uplink slots, or a subslot, on a packet data channel and builds the grant for them.
    fn pdch_reserve(&mut self, ssi: u32, delay: usize, slots: Vec<TdmaTime>, subslot: bool) -> BasicSlotgrant {
        let num_slots = slots.len();
        let capacity_allocation = match self.ul_reserve_grant(ssi, slots, subslot, None) {
            1 => BasicSlotgrantCapAlloc::FirstSubslotGranted,
            2 => BasicSlotgrantCapAlloc::SecondSubslotGranted,
            _ => BasicSlotgrantCapAlloc::from_req_slotcount(num_slots),
        };
        let granting_delay = match delay {
            0 => BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity,
            n => BasicSlotgrantGrantingDelay::DelayNOpportunities(n as u8),
        };
        BasicSlotgrant {
            capacity_allocation,
            granting_delay,
        }
    }

    /// The first run of free uplink slots on a packet data channel for a grant that goes out in the
    /// downlink slot `ts`, with its granting delay. The run has at most `wanted` slots and a length
    /// that a grant can name (clause 21.5.6); `in_full`, it has all of them. If several MSs are on
    /// the channel, one slot stays free after a reserved one, where the others can ask for capacity
    /// by random access.
    fn pdch_find_slots(&self, ts: TdmaTime, ssi: u32, wanted: usize, in_full: bool) -> Option<(usize, Vec<TdmaTime>)> {
        let reserved = |slot: TdmaTime| self.ul_slot_is_reserved(slot);
        let shared = self.pdch_ms.iter().filter(|m| m.is_on(ts.t) && m.stay == PdchStay::OnChannel).count() > 1;

        let mut delay = 0;
        let mut run: Vec<TdmaTime> = Vec::with_capacity(wanted);
        for slot in self.pdch_slots_from(ts, ssi) {
            // Frame 18 is left out as everywhere, but counts for the delay (clause 23.5.2.2.2)
            let usable = slot.f != 18 && !reserved(slot) && !(shared && run.is_empty() && reserved(slot.add_timeslots(-4)));
            if usable {
                run.push(slot);
                if run.len() == wanted {
                    break;
                }
            } else {
                if !run.is_empty() && !in_full {
                    break;
                }
                delay += run.len() + 1;
                run.clear();
            }
        }
        if !in_full {
            run.truncate([8, 6, 5, 4, 3, 2, 1].into_iter().find(|&n| n <= run.len())?);
        } else if run.len() < wanted {
            return None;
        }
        (delay <= MAX_GRANTING_DELAY_OPPORTUNITIES).then_some((delay, run))
    }

    /// The first free uplink subslot on a packet data channel for a grant that goes out in the
    /// downlink slot `ts`, with its granting delay, which is at most `max_delay`.
    fn pdch_find_subslot(&self, ts: TdmaTime, ssi: u32, max_delay: usize) -> Option<(usize, TdmaTime)> {
        self.pdch_slots_from(ts, ssi).enumerate().take(max_delay + 1).find(|(_, slot)| {
            let sched = &self.ulsched[slot.t as usize - 1][self.ul_ts_to_sched_index(slot)];
            slot.f != 18 && (sched.ul1.is_none() || sched.ul2.is_none())
        })
    }

    /// The slots of the packet data channel of `ssi` from `first` on, in the order in which a granting
    /// delay counts them: "all the slots appropriate to that channel shall be counted continuously"
    /// (TS 100 392-2 clause 23.3.5). For an MS on none, the slots with the number of `first`.
    fn pdch_slots_from(&self, first: TdmaTime, ssi: u32) -> impl Iterator<Item = TdmaTime> + use<> {
        let mut slots = [false; 4];
        slots[first.t as usize - 1] = true;
        let slots = self.pdch_ms.iter().find(|m| m.ssi == ssi && m.stay != PdchStay::Released).map_or(slots, |m| m.slots);
        (0..(MACSCHED_NUM_FRAMES as i32 - 1) * 4).map(move |i| first.add_timeslots(i)).filter(move |slot| slots[slot.t as usize - 1])
    }

    /// How many uplink slots `ssi` has left when the downlink slot `ts` goes out. On a channel with
    /// several timeslots, that can include the one before: it is on air after this downlink slot.
    fn ul_slots_still_granted(&self, ts: TdmaTime, ssi: u32) -> usize {
        let before = ts.add_timeslots(-1);
        let sched = &self.ulsched[before.t as usize - 1][self.ul_ts_to_sched_index(&before)];
        let has_it = self.pdch_ms.iter().any(|m| m.ssi == ssi && m.is_on(before.t)) && (sched.ul1 == Some(ssi) || sched.ul2 == Some(ssi));
        self.ul_slots_granted_from(ts, ssi) + usize::from(has_it)
    }

    /// How many uplink slots are reserved for `ssi` from the slot `first` on.
    fn ul_slots_granted_from(&self, first: TdmaTime, ssi: u32) -> usize {
        self.pdch_slots_from(first, ssi)
            .map(|slot| &self.ulsched[slot.t as usize - 1][self.ul_ts_to_sched_index(&slot)])
            .filter(|sched| sched.ul1 == Some(ssi) || sched.ul2 == Some(ssi))
            .count()
    }

    /// Takes the uplink slots that are reserved for `ssi` from the slot `first` on back.
    fn ul_take_back_slots(&mut self, first: TdmaTime, ssi: u32) {
        for slot in self.pdch_slots_from(first, ssi) {
            let index = self.ul_ts_to_sched_index(&slot);
            self.ulsched[slot.t as usize - 1][index].take_back(ssi);
        }
    }

    /// Takes every uplink slot from TS2 to TS4 that is reserved for `ssi` back.
    fn ul_take_back_all_slots(&mut self, ssi: u32) {
        self.ulsched[1..].iter_mut().flatten().for_each(|sched| sched.take_back(ssi));
    }

    /// Returns schedule info for the given uplink timeslot and full-or-subslot
    /// If Both is requested, schedule is assumed to have matching allocation for two subslots
    /// If not, a warning is issued and None is returned.
    pub fn ul_get_slot_owner(&self, ts: TdmaTime, slot: PhyBlockNum) -> Option<u32> {
        let sched = &self.ulsched[ts.t as usize - 1][self.ul_ts_to_sched_index(&ts)];
        match slot {
            PhyBlockNum::Block1 => sched.ul1,
            PhyBlockNum::Block2 => sched.ul2,
            PhyBlockNum::Both => {
                if sched.ul1 != sched.ul2 {
                    tracing::warn!("ul_get_slot_owner: requested Both but ul1 {:?} != ul2 {:?}", sched.ul1, sched.ul2);
                    return None;
                }
                sched.ul1
            }
            PhyBlockNum::Undefined => None,
        }
    }

    fn ul_get_usage(&self, ts: TdmaTime) -> AccessAssignUlUsage {
        let ul_sched = &self.ulsched[ts.t as usize - 1][self.ul_ts_to_sched_index(&ts)];
        match (ul_sched.ul1, ul_sched.ul2) {
            // A reserved slot with a usage_marker gets `Traffic(marker)` so the
            // MS that holds the reservation can identify its slot from AACH and
            // continue a fragmented uplink burst (MacFragUl → MacEndUl). Without
            // a marker, the MS abandons the burst after one slot — see the
            // comment on `next_usage_marker` for the failure mode this fixes.
            (Some(_), Some(_)) => {
                if let Some(marker) = ul_sched.usage_marker {
                    AccessAssignUlUsage::Traffic(marker)
                } else {
                    AccessAssignUlUsage::AssignedOnly
                }
            }
            (Some(_), None) => {
                if let Some(marker) = ul_sched.usage_marker {
                    AccessAssignUlUsage::Traffic(marker)
                } else {
                    AccessAssignUlUsage::CommonAndAssigned
                }
            }
            (None, None) => AccessAssignUlUsage::CommonOnly,
            _ => unreachable!("ul2 can't be set with ul1 None"),
        }
    }

    /// Allocate a fresh usage marker for a multi-slot reservation in `timeslot`.
    /// The marker is taken from the per-timeslot rotating cursor in the valid
    /// range [4, 62]. ETSI reserves 0 (Unallocated), 1-3, and 63 (Common
    /// linearisation), so we skip those.
    ///
    /// We don't track outstanding markers — the cursor just wraps. With only
    /// a handful of in-flight reservations per timeslot at any moment and 59
    /// valid markers to choose from, accidental reuse is improbable, and even
    /// if it happens the consequence is benign (the other MS would see its
    /// marker re-issued in a different slot and re-attempt).
    fn alloc_usage_marker(&mut self, timeslot: u8) -> u8 {
        let idx = (timeslot as usize - 1).min(3);
        let marker = self.next_usage_marker[idx];
        // Advance cursor, wrapping in [4, 62].
        let next = if marker >= 62 { 4 } else { marker + 1 };
        self.next_usage_marker[idx] = next;
        marker
    }

    ////////// DOWNLINK SCHEDULING /////////

    /// Total queued downlink scheduling elements across all timeslots plus the next-slot carry-over.
    /// A cheap backlog gauge for the health monitor's Congestion domain (read once per tick).
    pub fn dl_queue_depth(&self) -> usize {
        self.dltx_queues.iter().map(|q| q.len()).sum::<usize>() + self.dltx_next_slot_queue.len()
    }

    /// Registers that we should transmit a MAC-RESOURCE or similar with a grant, somewhere this tick.
    /// `usage_marker` is set when the grant covers >1 slot — the MS uses it to identify the reservation
    /// when continuing the burst on the second slot (per ETSI §21.4.3.2). Single-slot grants pass None.
    pub fn dl_enqueue_grant(&mut self, ts: u8, addr: TetraAddress, grant: BasicSlotgrant, usage_marker: Option<u8>) {
        if ts == 1 && !self.allow_mcch() && !self.circuits.is_active(Direction::Dl, self.carrier_num, ts) {
            tracing::debug!(
                "dl_enqueue_grant: carrier={} ignoring TS1 grant for {} because MCCH is disabled in mode {:?}",
                self.carrier_num,
                addr,
                self.downlink_mode
            );
            return;
        }
        tracing::debug!(
            "dl_enqueue_grant: ts {} enqueueing PDU {:?} for addr {} marker {:?}",
            ts,
            grant,
            addr,
            usage_marker
        );
        let elem = DlSchedElem::Grant(addr, grant, usage_marker);
        self.dltx_queues[ts as usize - 1].push(elem);
    }

    pub fn dl_enqueue_random_access_ack(&mut self, ts: u8, addr: TetraAddress) {
        // On a packet data channel with several timeslots everything waits in one queue
        let ts = self.pdch_ms.iter().find(|m| m.ssi == addr.ssi && m.sends_on(ts)).map_or(ts, |m| m.ts);
        if ts == 1 && !self.allow_mcch() && !self.circuits.is_active(Direction::Dl, self.carrier_num, ts) {
            tracing::debug!(
                "dl_enqueue_random_access_ack: carrier={} ignoring TS1 random-access ack for {} because MCCH is disabled in mode {:?}",
                self.carrier_num,
                addr,
                self.downlink_mode
            );
            return;
        }
        tracing::debug!(
            "dl_enqueue_random_access_ack: ts {} enqueueing random access acknowledgementfor addr {}",
            ts,
            addr
        );
        let elem = DlSchedElem::RandomAccessAck(addr);
        self.dltx_queues[ts as usize - 1].push(elem);
    }

    /// Acknowledges a random access on an assigned channel, together with the grant that answers
    /// it (enqueue it after `dl_enqueue_grant` for the same address and timeslot) or on its own
    /// when the access carried no capacity request.
    pub fn dl_enqueue_grant_random_access_ack(&mut self, ts: u8, addr: TetraAddress) {
        tracing::debug!(
            "dl_enqueue_grant_random_access_ack: ts {} acknowledging random access of {} on the assigned channel",
            ts,
            addr
        );
        self.dltx_queues[ts as usize - 1].push(DlSchedElem::GrantRandomAccessAck(addr));
    }

    /// True when the uplink slot at `ts` is reserved for a radio (granted signalling).
    pub fn ul_slot_is_reserved(&self, ts: TdmaTime) -> bool {
        self.ulsched[ts.t as usize - 1][self.ul_ts_to_sched_index(&ts)].ul1.is_some()
    }

    fn identify_timeslots_for_ssi(&self, addr: Option<TetraAddress>, link_id: LinkId) -> [u8; NUM_TIMESLOTS] {
        let Some(addr) = addr else {
            tracing::warn!("identify_timeslots_for_ssi: MAC-RESOURCE has no address, dropping");
            return [0, 0, 0, 0];
        };

        // An MS on a packet data channel is not listening to the MCCH: everything addressed to it
        // individually goes out on that channel, whichever link the request names.
        if addr.ssi_type != SsiType::Gssi
            && let Some(pdch_ts) = self.pdch_of(addr.ssi)
        {
            return [pdch_ts, 0, 0, 0];
        }

        if addr.ssi_type == SsiType::Gssi || link_id == 0 {
            if self.allow_mcch() {
                return [1, 0, 0, 0];
            }
            tracing::debug!(
                "identify_timeslots_for_ssi: carrier={} mode {:?} has no MCCH for addr {}, dropping linkless/common-control routing",
                self.carrier_num,
                self.downlink_mode,
                addr
            );
            return [0, 0, 0, 0];
        }

        let Ok(link_ts) = u8::try_from(link_id) else {
            tracing::warn!(
                "identify_timeslots_for_ssi: invalid link_id {} for {}, {}",
                link_id,
                addr,
                if self.allow_mcch() {
                    "defaulting to ts1"
                } else {
                    "dropping on carrier without MCCH"
                }
            );
            return if self.allow_mcch() { [1, 0, 0, 0] } else { [0, 0, 0, 0] };
        };

        if !(1..=NUM_TIMESLOTS as u8).contains(&link_ts) {
            tracing::warn!(
                "identify_timeslots_for_ssi: link_id {} is outside TS range for {}, {}",
                link_id,
                addr,
                if self.allow_mcch() {
                    "defaulting to ts1"
                } else {
                    "dropping on carrier without MCCH"
                }
            );
            return if self.allow_mcch() { [1, 0, 0, 0] } else { [0, 0, 0, 0] };
        }

        if self.circuits.is_active(Direction::Dl, self.carrier_num, link_ts) {
            if self.allow_mcch() {
                tracing::debug!(
                    "identify_timeslots_for_ssi: link TS {} is active DL traffic for {}, routing normal signaling on ts1",
                    link_ts,
                    addr
                );
                return [1, 0, 0, 0];
            }
            tracing::debug!(
                "identify_timeslots_for_ssi: carrier={} has no MCCH, routing assigned-channel signaling for {} on active DL traffic ts {}",
                self.carrier_num,
                addr,
                link_ts
            );
            return [link_ts, 0, 0, 0];
        }

        if !self.allow_mcch() && link_ts == 1 {
            tracing::debug!(
                "identify_timeslots_for_ssi: carrier={} has no MCCH and link_ts=1 for {}, dropping",
                self.carrier_num,
                addr
            );
            return [0, 0, 0, 0];
        }

        [link_ts, 0, 0, 0]
    }

    fn dl_enqueue_tma_on_timeslots(
        &mut self,
        timeslots: [u8; NUM_TIMESLOTS],
        pdu: MacResource,
        sdu: BitBuffer,
        tx_reporter: Option<TxReporter>,
    ) {
        // Queue the message for all timeslots on which we should transmit this message.
        // The loop basically prevents cloning the last element.
        for i in 0..NUM_TIMESLOTS {
            let ts = timeslots[i];
            if ts == 0 {
                if i == 0 {
                    tracing::debug!(
                        "dl_enqueue_tma_on_timeslots: carrier={} dropping unschedulable {:?} (mode {:?})",
                        self.carrier_num,
                        pdu,
                        self.downlink_mode
                    );
                }
                break;
            }
            let next_ts = if i < NUM_TIMESLOTS - 1 { timeslots[i + 1] } else { 0 };
            assert!(ts > 0);

            // If this PDU carries a chan_alloc element (DConnect/DConnectAck MCCH), check if we
            // already sent one this frame. DConnect MCCH (113 bits) + DConnectAck MCCH (110 bits)
            // = 223 bits > 216-bit slot capacity. Defer the second one to the next frame.
            let deferred = if ts == 1 && self.allow_mcch() && pdu.chan_alloc_element.is_some() {
                if self.mcch_chan_alloc_sent_this_frame {
                    true // Defer this one to next frame
                } else {
                    self.mcch_chan_alloc_sent_this_frame = true;
                    false // First one goes normally
                }
            } else {
                false
            };

            tracing::debug!(
                "dl_enqueue_tma: ts {}{} enqueueing PDU {:?} SDU {}",
                ts,
                if tx_reporter.is_some() { " reported" } else { "" },
                pdu,
                sdu.dump_bin(),
            );

            if deferred {
                tracing::debug!("dl_enqueue_tma: ts {} deferring chan_alloc PDU to next frame (slot capacity)", ts);
                let elem = DlSchedElem::Resource(pdu, sdu, tx_reporter);
                self.dltx_next_slot_queue.push(elem);
                break;
            } else if next_ts > 0 {
                // There is another ts for which we need to transmit this message.
                // Clone the message now and push it to the current ts.
                let elem = DlSchedElem::Resource(pdu.clone(), sdu.clone(), tx_reporter.clone());
                self.dltx_queues[ts as usize - 1].push(elem);
            } else {
                // This is the last ts on which we need to transmit this message
                let elem = DlSchedElem::Resource(pdu, sdu, tx_reporter);
                self.dltx_queues[ts as usize - 1].push(elem);
                break;
            }
        }
    }

    pub fn dl_enqueue_tma(&mut self, pdu: MacResource, sdu: BitBuffer, tx_reporter: Option<TxReporter>) {
        let timeslots = self.identify_timeslots_for_ssi(pdu.addr, 0);
        self.dl_enqueue_tma_on_timeslots(timeslots, pdu, sdu, tx_reporter);
    }

    /// Grants the addressed MS one uplink subslot on the channel the signalling goes out on, to
    /// carry the layer 2 acknowledgement of an acknowledged PDU whose channel allocation moves it
    /// away (TS 100 392-2 clause 23.5.4.3.1 b): the MS sends in the granted subslot on the current
    /// channel, "position of grant" 0 (clause 21.4.3.1), and moves after it. On the assigned
    /// channel it has no uplink capacity of its own for the acknowledgement. The grant joins the
    /// MS's MAC-RESOURCE when the slot is built. Returns whether a subslot was found.
    pub fn ul_grant_ack_before_channel_change(&mut self, addr: TetraAddress, link_id: LinkId) -> bool {
        // Only signalling on the MCCH: an MS addressed on another timeslot is on that channel
        // already, and an uplink subslot there would collide with its traffic.
        let ts = self.identify_timeslots_for_ssi(Some(addr), link_id)[0];
        if ts != 1 {
            return false;
        }
        match self.ul_process_cap_req(ts, addr, &ReservationRequirement::Req1Subslot) {
            Some((grant, usage_marker)) => {
                self.dl_enqueue_grant(ts, addr, grant, usage_marker);
                true
            }
            None => false,
        }
    }

    pub fn dl_enqueue_tma_for_link(&mut self, link_id: LinkId, pdu: MacResource, sdu: BitBuffer, tx_reporter: Option<TxReporter>) {
        let timeslots = self.identify_timeslots_for_ssi(pdu.addr, link_id);
        self.dl_enqueue_tma_on_timeslots(timeslots, pdu, sdu, tx_reporter);
    }

    /// Consumes and returns true if a pending random access ack exists for the given SSI on
    /// this timeslot. Used when building STCH blocks so the MAC-RESOURCE can carry
    /// random_access_flag=true per ETSI 21.4.3.1.
    pub fn take_pending_ra_ack(&mut self, ts: u8, ssi: u32) -> bool {
        let pending = &mut self.pending_ra_acks[ts as usize - 1];
        if let Some(pos) = pending.iter().position(|&s| s == ssi) {
            pending.remove(pos);
            true
        } else {
            false
        }
    }

    /// Enqueue a pre-built STCH block for FACCH/stealing on a traffic timeslot.
    /// The block must be 124 type1 bits containing MAC-U-SIGNAL header + TM-SDU.
    pub fn dl_enqueue_stealing(&mut self, ts: u8, block: BitBuffer, tx_reporter: Option<TxReporter>) {
        tracing::info!("dl_enqueue_stealing: ts {} enqueueing STCH block ({} bits)", ts, block.get_len());
        self.dltx_queues[ts as usize - 1].push(DlSchedElem::Stealing(StchItem::Ready(block, None, tx_reporter)));
    }

    /// Enqueues a full stolen slot: `first` goes in the first half slot, `second` in the second
    /// half slot (both STCH, ETSI TS 100 392-2 clause 23.8.4.2.1).
    pub fn dl_enqueue_stealing_full_slot(&mut self, ts: u8, first: BitBuffer, second: BitBuffer, tx_reporter: Option<TxReporter>) {
        tracing::info!(
            "dl_enqueue_stealing_full_slot: ts {} enqueueing STCH blocks ({} + {} bits)",
            ts,
            first.get_len(),
            second.get_len()
        );
        self.dltx_queues[ts as usize - 1].push(DlSchedElem::Stealing(StchItem::Ready(first, Some(second), tx_reporter)));
    }

    /// Enqueue an encrypted PDU for FACCH/stealing on a traffic timeslot. Its STCH block(s) are
    /// built and encrypted only when the slot it goes out in is known (see [`build_stch`]); the
    /// caller has checked that it fits one stolen slot.
    pub fn dl_enqueue_stealing_ciphered(
        &mut self,
        ts: u8,
        pdu: MacResource,
        sdu: BitBuffer,
        chan_alloc: Option<ChanAllocElement>,
        tx_reporter: Option<TxReporter>,
    ) {
        tracing::info!("dl_enqueue_stealing_ciphered: ts {} enqueueing encrypted FACCH PDU ({} SDU bits)", ts, sdu.get_len());
        self.dltx_queues[ts as usize - 1].push(DlSchedElem::Stealing(StchItem::Ciphered { pdu, sdu, chan_alloc, tx_reporter }));
    }

    fn dl_enqueue_tma_frag_next_frame(&mut self, fragger: BsFragger) {
        tracing::debug!("dl_enqueue_tma_frag_next_frame: enqueueing {:?}", fragger);
        let elem = DlSchedElem::FragBuf(fragger);
        self.dltx_next_slot_queue.push(elem);
    }

    /// Enqueue a TMA PDU to be transmitted on the NEXT frame (ts1, frame N+1).
    /// Use this to deliberately separate two MCCH messages that would overflow the slot
    /// if sent together (e.g. DConnect MCCH + DConnectAck MCCH = 223 bits > 216-bit slot).
    pub fn dl_enqueue_tma_next_frame(&mut self, pdu: MacResource, sdu: BitBuffer, tx_reporter: Option<TxReporter>) {
        tracing::debug!(
            "dl_enqueue_tma_next_frame: deferring PDU {:?} SDU {} to next frame",
            pdu,
            sdu.dump_bin()
        );
        let elem = DlSchedElem::Resource(pdu, sdu, tx_reporter);
        self.dltx_next_slot_queue.push(elem);
    }

    pub fn dl_schedule_tmb(&mut self, _traffic: BitBuffer, _ts: &TdmaTime) {
        unimplemented!("Broadcast scheduling not implemented yet");
    }

    // pub fn dl_schedule_tmd(&mut self, _traffic: BitBuffer, _ts: &TdmaTime) {
    //     unimplemented!("Traffic scheduling not implemented yet");
    // }

    pub fn dl_schedule_tmd(&mut self, ts: u8, block: Vec<u8>) {
        self.circuits.put_block(self.carrier_num, ts, block);
    }

    pub fn circuit_is_active(&self, dir: Direction, ts: u8) -> bool {
        self.circuits.is_active(dir, self.carrier_num, ts)
    }

    /// Downlink voice blocks waiting to be transmitted on this timeslot.
    pub fn dl_queued_block_count(&self, ts: u8) -> usize {
        self.circuits.queued_block_count(self.carrier_num, ts)
    }

    pub fn duplex_peer_route(&self, ts: u8) -> Option<(u16, u8)> {
        self.circuits.get_ul_peer_route(self.carrier_num, ts)
    }

    pub fn dl_media_source(&self, ts: u8) -> Option<CircuitDlMediaSource> {
        self.circuits.get_dl_media_source(self.carrier_num, ts)
    }

    pub fn set_dl_media_source(&mut self, ts: u8, source: CircuitDlMediaSource) -> bool {
        self.circuits.set_dl_media_source(self.carrier_num, ts, source)
    }

    pub fn close_circuit(&mut self, dir: Direction, ts: u8) -> Option<Circuit> {
        // Clearing hangtime here is safe: if the circuit is gone, this timeslot is no longer in use.
        if (1..=4).contains(&ts) {
            self.hangtime[ts as usize - 1] = false;
            self.force_ul_traffic_decode[ts as usize - 1] = false;
        }
        self.circuits.close_circuit(dir, self.carrier_num, ts)
    }

    pub fn create_circuit(&mut self, dir: Direction, circuit: Circuit) {
        if !self.supports_assigned_traffic_ts(circuit.ts) {
            tracing::warn!(
                "BsChannelScheduler::create_circuit: rejecting {:?} circuit on carrier={} ts {} in mode {:?}",
                dir,
                self.carrier_num,
                circuit.ts,
                self.downlink_mode
            );
            return;
        }
        // New/updated circuit implies traffic mode. Voice also takes the slot from packet data: the
        // AACH then carries the call's usage marker, which sends an MS on the PDCH back to the MCCH.
        if (1..=4).contains(&circuit.ts) {
            self.hangtime[circuit.ts as usize - 1] = false;
            self.pdch_give_up_timeslot(circuit.ts);
        }
        self.circuits.create_circuit(dir, circuit);
    }

    /// Takes a block or None value.
    /// If block is present and some signalling channel, and space is available,
    /// adds a trailing Null PDU.
    /// If blk is None, returns None.
    /// Otherwise, returns blk unchanged (eg. for SYNC, broadcast, etc).
    pub fn try_add_null_pdus(&mut self, blk: Option<TmvUnitdataReq>) -> Option<TmvUnitdataReq> {
        // A null pdu in a slot:
        // 0000000000010000100000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
        // Oddly, the fill_bits ind is set to 0, while a fill bit is indeed present to fill the slot.
        // We replicate that behavior here.
        if let Some(mut b) = blk {
            // STCH: MAC-U-SIGNAL occupies entire half-slot (3-bit header + 121-bit TM-SDU).
            // No additional MAC PDUs may be concatenated; receiver passes all bits after header to LLC.
            // Adding a null PDU would corrupt TM-SDU (misinterpreted as optional CMCE element flags).
            if b.logical_channel == LogicalChannel::SchHd || b.logical_channel == LogicalChannel::SchF {
                if b.mac_block.get_len_remaining() >= NULL_PDU_LEN_BITS {
                    tracing::trace!("try_add_null_pdus: closing blk with Null PDU");

                    // We have room for a Null PDU
                    let mut null_pdu = MacResource::null_pdu();
                    null_pdu.length_ind = 2; // Null PDU is 16 bits
                    let _ = null_pdu.update_len_and_fill_ind(0);
                    null_pdu.to_bitbuf(&mut b.mac_block);

                    // TODO FIXME: it's possibly the best idea to still add fill bits trailing this null pdu.
                    // Check real-world captures.
                } else {
                    tracing::debug!(
                        "try_add_null_pdus: not enough space for Null PDU in block, got {} bits remaining",
                        b.mac_block.get_len_remaining()
                    );
                }
            }

            Some(b)
        } else {
            None
        }
    }

    /// Returns a mutable reference to the first scheduled resource for the given timeslot and address
    pub fn dl_get_scheduled_resource_for_ssi(&mut self, ts: TdmaTime, addr: &TetraAddress) -> Option<&mut DlSchedElem> {
        let queue = &mut self.dltx_queues[ts.t as usize - 1];

        for index in 0..queue.len() {
            let elem = &mut queue[index];
            if let DlSchedElem::Resource(pdu, _sdu, _repeat) = elem {
                if let Some(pdu_ssi) = pdu.addr {
                    if pdu_ssi.ssi == addr.ssi {
                        // Found a resource for this address
                        return queue.get_mut(index);
                    }
                }
            }
        }
        // No resource for this address was found
        None
    }

    /// Make a minimal resource to contain a grant or a random access acknowledgement
    pub fn dl_make_minimal_resource(addr: &TetraAddress, grant: Option<BasicSlotgrant>, random_access_ack: bool) -> MacResource {
        let mut pdu = MacResource {
            fill_bits: false, // updated later
            pos_of_grant: 0,
            encryption_mode: 0,
            random_access_flag: random_access_ack,
            length_ind: 0, // updated later
            addr: Some(*addr),
            event_label: None,
            usage_marker: None,
            power_control_element: None,
            slot_granting_element: grant,
            chan_alloc_element: None,
        };
        pdu.update_len_and_fill_ind(0);
        pdu
    }

    /// Takes and removes all grants and random access acknowledgements from the given timeslot's queue, returning them as a vec.
    pub fn dl_take_all_grants_and_acks(&mut self, timeslot: u8) -> Vec<DlSchedElem> {
        let queue = &mut self.dltx_queues[timeslot as usize - 1];
        let mut taken = Vec::new();

        let mut i = 0;
        while i < queue.len() {
            if matches!(
                queue[i],
                DlSchedElem::Grant(..) | DlSchedElem::RandomAccessAck(_) | DlSchedElem::GrantRandomAccessAck(_)
            ) {
                let elem = queue.remove(i);
                taken.push(elem);
            } else {
                i += 1;
            }
        }
        taken
    }

    /// Removes all elements from the schedule, except stolen blocks. This function is used
    /// when leaving hangtime to clear out any stale grants, resources, etc that can only be processed in signaling mode,
    /// while keeping stealing blocks that may still need to be transmitted via FACCH.
    /// Discarded elements are reported as such via tx_reporter if available. Returns true if elements were discarded.
    pub fn dl_drop_all_except_stolen(&mut self, timeslot: u8) -> bool {
        let queue = &mut self.dltx_queues[timeslot as usize - 1];
        let mut i = 0;
        let mut item_was_discarded = false;
        while i < queue.len() {
            if matches!(queue[i], DlSchedElem::Stealing(..)) {
                i += 1;
            } else {
                // Found a to-be-discarded element.
                // Remove, log, and call tx_reporter::mark_discarded() if applicable.
                // Logged at debug because this fires during normal hangtime entry/exit
                // races and isn't an anomaly worth surfacing as a warning. Per
                // proxiboi69 in MidnightBlueLabs/tetra-bluestation PR #85.
                let elem = queue.remove(i);
                item_was_discarded = true;
                tracing::debug!("dl_drop_all_except_stolen: discarding scheduled {:?} on ts {}", elem, timeslot);

                match elem {
                    DlSchedElem::Resource(_, _, tx_reporter) => {
                        // Report as discarded manually
                        if let Some(tx_reporter) = tx_reporter {
                            tx_reporter.mark_discarded();
                        }
                    }

                    DlSchedElem::FragBuf(_) => {
                        // Fragger self-marks any unsent fragments as discarded when dropped, so we don't need to do anything here.
                    }

                    DlSchedElem::RandomAccessAck(addr) => {
                        // Save the SSI so the next STCH for this address can carry
                        // random_access_flag=true (ETSI 21.4.3.1)
                        self.pending_ra_acks[timeslot as usize - 1].push(addr.ssi);
                    }

                    DlSchedElem::Grant(..) | DlSchedElem::Broadcast(_) | DlSchedElem::GrantRandomAccessAck(_) => {
                        // Silently dropped as internal or not equipped with a tx_reporter. A grant's
                        // random access acknowledgement goes with its grant.
                    }
                    _ => unreachable!(),
                }
            }
        }

        item_was_discarded
    }

    pub fn dl_integrate_sched_elems_for_timeslot(&mut self, ts: TdmaTime) {
        // Remove all grants and acks from queue and collect them into a vec
        let grants_and_acks = self.dl_take_all_grants_and_acks(ts.t);

        // Process grants and acks
        for elem in grants_and_acks {
            // Try to find existing resource for this address
            let addr = match &elem {
                DlSchedElem::Grant(addr, _, _) => addr,
                DlSchedElem::RandomAccessAck(addr) | DlSchedElem::GrantRandomAccessAck(addr) => addr,
                _ => unreachable!("BUG: unhandled match variant -- should never be reached"),
            };
            let mac_resource = self.dl_get_scheduled_resource_for_ssi(ts, addr);
            match mac_resource {
                Some(DlSchedElem::Resource(pdu, _sdu, _repeat)) => {
                    // Integrate grant into the resource
                    match &elem {
                        DlSchedElem::Grant(_, grant, usage_marker) => {
                            tracing::debug!(
                                "dl_integrate_sched_elems_for_timeslot: Integrating grant {:?} into resource for addr {} marker {:?}",
                                grant,
                                addr,
                                usage_marker,
                            );
                            pdu.slot_granting_element = Some(grant.clone());
                            // Carry the marker through so the MS knows what to
                            // tag its reservation with on the next UL slot.
                            // Don't overwrite a marker we already set (e.g.
                            // when the grant came after an ACK that already
                            // populated it).
                            if pdu.usage_marker.is_none() {
                                pdu.usage_marker = *usage_marker;
                            }
                        }
                        DlSchedElem::RandomAccessAck(_) | DlSchedElem::GrantRandomAccessAck(_) => {
                            tracing::debug!(
                                "dl_integrate_sched_elems_for_timeslot: Integrating ack into resource for addr {}",
                                addr
                            );
                            pdu.random_access_flag = true;
                        }
                        _ => unreachable!("BUG: unhandled match variant -- should never be reached"),
                    }
                }
                None => {
                    // No resource for this address was found, create a new one

                    let pdu = match &elem {
                        DlSchedElem::Grant(_, grant, usage_marker) => {
                            tracing::debug!(
                                "dl_integrate_sched_elems_for_timeslot: Creating new resource for addr {} with grant {:?} marker {:?}",
                                addr,
                                grant,
                                usage_marker,
                            );
                            let mut pdu = Self::dl_make_minimal_resource(addr, Some(grant.clone()), false);
                            pdu.usage_marker = *usage_marker;
                            pdu
                        }
                        DlSchedElem::RandomAccessAck(_) | DlSchedElem::GrantRandomAccessAck(_) => {
                            tracing::debug!(
                                "dl_integrate_sched_elems_for_timeslot: Creating new resource for addr {} with ack",
                                addr
                            );
                            Self::dl_make_minimal_resource(addr, None, true)
                        }
                        _ => unreachable!("BUG: unhandled match variant -- should never be reached"),
                    };

                    // Push new resource into the queue. These do not need a tx_reporter
                    let dlsched_res = DlSchedElem::Resource(pdu, BitBuffer::new(0), None);
                    self.dltx_queues[ts.t as usize - 1].push(dlsched_res);
                }
                _ => unreachable!("BUG: unhandled match variant -- should never be reached"),
            }
        }
    }

    fn dl_build_block_from_signalling_schedule(&mut self, ts: TdmaTime) -> Option<BitBuffer> {
        let mut buf_opt = None;
        // Key stream of this slot, for at most one encrypted PDU (TS 100 392-7 clause 6.4.2.2).
        let cipher = self.cipher.clone();
        let mut slot_cipher = cipher.as_deref().map(|c| crate::umac::subcomp::bs_frag::SlotCipher {
            cipher: c, carrier: self.carrier_num, time: ts,
            kss: c.kss(self.carrier_num, ts, false),
            kss_offset: 0,
            used: false,
        });

        while !self.dltx_queues[ts.t as usize - 1].is_empty() {
            let opt = self.dl_take_prioritized_sched_item(ts);

            match opt {
                Some(sched_elem) => {
                    match sched_elem {
                        DlSchedElem::Broadcast(_) => {
                            unimplemented_log!("finalize_ts_for_tick: Broadcast scheduling not implemented");
                        }

                        DlSchedElem::Resource(mut pdu, sdu, tx_reporter) => {
                            if self.is_pdch(ts.t) {
                                let room = buf_opt.as_ref().map_or(SCH_F_CAP, |buf: &BitBuffer| buf.get_len_remaining());
                                if room < SCH_F_CAP && pdu.compute_header_len() + sdu.get_len_remaining() > room && is_al_data(&sdu) {
                                    // A segment of the advanced link is not fragmented: it is made to
                                    // fit a slot of its own (clause 22.3.3.2.3)
                                    self.dltx_next_slot_queue.push(DlSchedElem::Resource(pdu, sdu, tx_reporter));
                                    continue;
                                }
                                let waits = pdu.encryption_mode != 0 && slot_cipher.as_ref().is_none_or(|c| c.used);
                                if !waits {
                                    self.pdch_grant_answer(ts, &mut pdu, &sdu, room);
                                }
                            }
                            // Allocate bitbuf if not already done
                            let mut buf = buf_opt.unwrap_or_else(|| BitBuffer::new(SCH_F_CAP));
                            // Create fragger, either to send the whole PDU or to start fragmentation
                            let mut fragger = BsFragger::new(pdu, sdu, tx_reporter);
                            let status = fragger.get_next_chunk_ciphered(&mut buf, slot_cipher.as_mut());
                            if status.is_complete() && let Some(ssi) = fragger.allocates_channel_to() {
                                self.pdch_allocation_sent(ssi, ts);
                            }
                            if status.needs_retry() {
                                // Fragmentation was started and we have more chunks to send
                                // Enqueue fragger with remaining data for retrieval next frame
                                self.dl_enqueue_tma_frag_next_frame(fragger);
                            }
                            buf_opt = Some(buf);
                        }

                        DlSchedElem::FragBuf(mut fragger) => {
                            // Allocate bitbuf if not already done
                            let mut buf = buf_opt.unwrap_or_else(|| BitBuffer::new(SCH_F_CAP));
                            let status = fragger.get_next_chunk_ciphered(&mut buf, slot_cipher.as_mut());
                            if status.is_complete() && let Some(ssi) = fragger.allocates_channel_to() {
                                self.pdch_allocation_sent(ssi, ts);
                            }
                            if status.needs_retry() {
                                // Fragmentation was continued and we still have more chunks to send
                                // Re-enqueue fragger with remaining data for retrieval next frame
                                self.dl_enqueue_tma_frag_next_frame(fragger);
                            }
                            buf_opt = Some(buf);
                        }

                        DlSchedElem::Stealing(item) => {
                            let tx_reporter = match item {
                                StchItem::Ready(_, _, tx_reporter) | StchItem::Ciphered { tx_reporter, .. } => tx_reporter,
                            };
                            // Stealing items should only appear on traffic timeslots; discard if found here
                            tracing::warn!(
                                "dl_build_block_from_signalling_schedule: Stealing item found on non-traffic ts {}, discarding",
                                ts.t
                            );
                            if let Some(tx_reporter) = tx_reporter {
                                tx_reporter.mark_discarded();
                            }
                        }

                        _ => {
                            tracing::error!("UMAC: finalize_ts_for_tick: unexpected DlSchedElem type {:?}, skipping", sched_elem);
                        }
                    }
                }
                None => {
                    // No more items to process, we can finalize this timeslot
                    break;
                }
            }
        }

        // If any signalling could not be sent this slot, it should be in the next slot queue.
        // Drain next_slot_queue into the front of the current slot queue so deferred PDUs are
        // sent before any newly-arriving ones in the next frame.  Using extend instead of swap
        // avoids a panic when the current queue already contains items (e.g. two back-to-back
        // P2P calls each deferring a chan_alloc PDU within the same tick).
        if !self.dltx_next_slot_queue.is_empty() {
            let current = &mut self.dltx_queues[ts.t as usize - 1];
            // Prepend: move deferred items to front, then re-append any items already queued.
            let mut merged = std::mem::take(&mut self.dltx_next_slot_queue);
            merged.extend(current.drain(..));
            *current = merged;
        }

        buf_opt
    }

    /// Adds a subslot for the answer to a PDU that goes out in the downlink slot `ts` of a packet
    /// data channel and is acknowledged on layer 2, if it still fits in the `room` left there (TS
    /// 100 392-2 clause 23.5.2.2.1 b). The MS would otherwise have to ask for it by random access,
    /// so only a subslot that comes soon is worth it, and none if the MS has slots anyway.
    fn pdch_grant_answer(&mut self, ts: TdmaTime, pdu: &mut MacResource, sdu: &BitBuffer, room: usize) {
        const MAX_DELAY: usize = 2;
        let Some(addr) = pdu.addr.filter(|a| a.ssi_type != SsiType::Gssi) else {
            return;
        };
        if pdu.slot_granting_element.is_some()
            || !awaits_l2_answer(sdu)
            || pdu.compute_header_len() + SLOT_GRANT_LEN + sdu.get_len_remaining() > room
            || self.ul_slots_still_granted(ts, addr.ssi) > 0
            || self.pdch_ms.iter().any(|m| m.ssi == addr.ssi && m.uninformed)
        {
            return;
        }
        if let Some((delay, slot)) = self.pdch_find_subslot(ts, addr.ssi, MAX_DELAY) {
            pdu.slot_granting_element = Some(self.pdch_reserve(addr.ssi, delay, vec![slot], true));
        }
    }

    /// Build traffic block for active circuit. Returns (tch_block, optional_stch_block):
    /// - tch_block: speech/silence (274 bits)
    /// - stch_block: STCH signaling (124 bits) for FACCH stealing (EN 300 392-2, clause 23.5)
    /// Also reports transmission, if a TxReporter was attached to the DlSchedElem::Stealing element
    fn dl_build_traffic_block(&mut self, ts: TdmaTime) -> (BitBuffer, Option<BitBuffer>, Option<BitBuffer>) {
        // Get speech data or silence
        let mut tch_buf = if let Some(block) = self.circuits.take_block(self.carrier_num, ts.t) {
            // Raw ACELP speech (274 bits for TCH/S). The Vec may be LARGER (e.g. 280
            // bits) and is clamped down to TCH_S_CAP. But a SHORTER block (e.g. a
            // truncated/garbage frame off the network) must not be clamped UP — that
            // would push set_raw_end past capacity and panic. Fall back to silence.
            if block.len() * 8 >= TCH_S_CAP {
                let mut buf = BitBuffer::from_vec(block);
                buf.set_raw_end(buf.get_raw_start() + TCH_S_CAP);
                buf
            } else {
                tracing::warn!(
                    "DL traffic carrier={} ts={}: queued voice block only {} bytes (<{} bits), sending silence",
                    self.carrier_num,
                    ts.t,
                    block.len(),
                    TCH_S_CAP
                );
                BitBuffer::new(TCH_S_CAP)
            }
        } else {
            // No voice data queued — send silence frame (all zeros).
            // This is normal during hangtime or between voice bursts.
            BitBuffer::new(TCH_S_CAP)
        };

        // Check for FACCH/stealing: take a queued Stealing item (highest priority signaling)
        let (stch_opt, stch2_opt, tx_reporter_opt) = {
            let q = &mut self.dltx_queues[ts.t as usize - 1];
            if let Some(i) = q.iter().position(|e| matches!(e, DlSchedElem::Stealing(..))) {
                match q.remove(i) {
                    DlSchedElem::Stealing(StchItem::Ready(buf, second, tx_reporter)) => (Some(buf), second, tx_reporter),
                    DlSchedElem::Stealing(StchItem::Ciphered { pdu, mut sdu, chan_alloc, tx_reporter }) => {
                        // Built and encrypted now, with the key stream of this very slot.
                        let cipher = self.cipher.clone();
                        let built = cipher.as_deref().and_then(|c| {
                            // SC3: individual addresses use the recipient's DCK, groups the CCK.
                            // No DCK (session ended): dropped below, never sent in clear.
                            let kss = match pdu.addr {
                                Some(addr) if c.is_class3() && addr.ssi_type != SsiType::Gssi => c
                                    .dck_for_address(addr)
                                    .map(|dck| c.kss_for_dck(self.carrier_num, ts, false, &dck))?,
                                None if c.is_class3() => return None,
                                _ => c.kss(self.carrier_num, ts, false),
                            };
                            build_stch(pdu, &mut sdu, chan_alloc, Some((c, &kss)))
                        });
                        match built {
                            Some((first, second)) => (Some(first), second, tx_reporter),
                            None => {
                                // Never sent in clear: without a cipher (or if it no longer fits) it is dropped.
                                tracing::error!("dl_build_traffic_block: encrypted FACCH PDU on ts {} could not be built, discarding", ts.t);
                                if let Some(tx_reporter) = tx_reporter {
                                    tx_reporter.mark_discarded();
                                }
                                (None, None, None)
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            } else {
                (None, None, None)
            }
        };

        // Warn about other queued signaling that can't be sent via stealing yet
        if stch_opt.is_none() && !self.dltx_queues[ts.t as usize - 1].is_empty() {
            tracing::warn!("dl_build_traffic_block: queued signaling on ts {} but no stealing item", ts.t);
        }

        // If desired, report transmission
        if let Some(tx_reporter) = tx_reporter_opt {
            tx_reporter.mark_transmitted();
        }

        // Encrypted call: XOR the speech with KSS(0 to 273). A stolen slot (STCH + TCH/S half,
        // KSS(216 to 352) for speech frame B) is not encrypted yet, so its speech half is replaced
        // by silence rather than sent in clear.
        if let Some(kss) = self.tch_kss(ts.t, ts, false) {
            if stch_opt.is_some() {
                tch_buf = BitBuffer::new(TCH_S_CAP);
            } else {
                tch_buf.seek(0);
                for &k in &kss {
                    tch_buf.xor_bit(k);
                }
                tch_buf.seek(0);
            }
        }

        if self.tch_is_encrypted(ts.t) && self.tch_kss(ts.t, ts, false).is_none() {
            // No valid recipient key: suppress queued speech, never emit plaintext.
            tch_buf = BitBuffer::new(TCH_S_CAP);
        }
        (tch_buf, stch_opt, stch2_opt)
    }

    /// Return first queued grant.
    /// If none; return first in-progress fragmented message.
    /// If none; return first to-be-transmitted resource.
    /// If none, return None.
    pub fn dl_take_prioritized_sched_item(&mut self, ts: TdmaTime) -> Option<DlSchedElem> {
        if ts.f == 18 {
            // No resources on frame 18
            return None;
        }

        // Map 1-based ts to 0-based index, bail on 0 or out of range.
        // (ts.t should always be 1..=4, but guard rather than unwrap so a bad ts can't
        // panic the scheduler.)
        if ts.t < 1 || (ts.t as usize) > self.dltx_queues.len() {
            tracing::warn!("dl_take_prioritized_sched_item: ts.t={} out of range, no item", ts.t);
            return None;
        }
        let slot = ts.t as usize - 1;
        let Some(q) = self.dltx_queues.get_mut(slot) else {
            return None;
        };

        // Return grants first
        if let Some(i) = q.iter().position(|e| matches!(e, DlSchedElem::Grant(..))) {
            return Some(q.remove(i));
        }

        // On a packet data channel a grant is counted from the slot that is being built, and the
        // PDU that carries it has been chosen to fit. It may interrupt a fragmented message (TS 100
        // 392-2 clause 23.4.2.1.1).
        if self.pdch_ms.iter().any(|m| m.occupies(ts.t))
            && let Some(i) = q
                .iter()
                .position(|e| matches!(e, DlSchedElem::Resource(pdu, ..) if pdu.slot_granting_element.is_some()))
        {
            return Some(q.remove(i));
        }

        // Return FragBufs next
        if let Some(i) = q.iter().position(|e| matches!(e, DlSchedElem::FragBuf(_))) {
            return Some(q.remove(i));
        }

        // Return Resources next
        if let Some(i) = q.iter().position(|e| matches!(e, DlSchedElem::Resource(_, _, _))) {
            return Some(q.remove(i));
        }

        // Return Stealing items last. They belong on traffic timeslots; surfacing them
        // here lets dl_build_block_from_signalling_schedule's Stealing arm discard any that
        // wrongly landed on a signalling slot, rather than leaving them queued forever
        // (which would also leak the traffic timeslot via has_pending_stealing).
        if let Some(i) = q.iter().position(|e| matches!(e, DlSchedElem::Stealing(..))) {
            return Some(q.remove(i));
        }

        None
    }

    pub fn tick_start(&mut self, ts: TdmaTime) {
        // Increment current time
        self.cur_dltime = self.cur_dltime.add_timeslots(1);
        self.dl_built_this_tick = false;
        assert!(
            ts == self.cur_dltime,
            "BsChannelScheduler tick_start: ts mismatch, expected {}, got {}",
            self.cur_dltime,
            ts
        );
    }

    /// Prepares a scheduled FUTURE timeslot for transfer to lmac and transmission
    /// Generates BBK block
    /// If the timeslot is not full, generates SYNC SB1/SB2 blocks.
    /// Increments cur_ts by one timeslot.
    /// Caller should check timestamp of returned DlTxElem to prevent desync
    pub fn finalize_ts_for_tick(&mut self) -> TmvUnitdataReqSlot {
        self.finalize_ts_for_tick_inner(true)
            .expect("primary carrier must always emit a downlink slot")
    }

    pub fn finalize_secondary_ts_for_tick(&mut self) -> Option<TmvUnitdataReqSlot> {
        self.finalize_ts_for_tick_inner(self.downlink_mode.emit_bcch())
    }

    fn clear_ul_schedule_for_tx_time(&mut self, ts: TdmaTime) {
        let index = self.ul_ts_to_sched_index(&ts.add_timeslots(-4));
        self.ulsched[ts.t as usize - 1][index].ul1 = None;
        self.ulsched[ts.t as usize - 1][index].ul2 = None;
        self.ulsched[ts.t as usize - 1][index].usage_marker = None;
    }

    fn finalize_ts_for_tick_inner(&mut self, emit_bcch: bool) -> Option<TmvUnitdataReqSlot> {
        // Reset the per-frame chan_alloc flag when we start processing ts1 (MCCH slot).
        // This allows the next DConnect MCCH to go normally while the subsequent DConnectAck
        // MCCH is deferred to the following frame.
        if self.cur_dltime.add_timeslots(MACSCHED_TX_AHEAD as i32).t == 1 && self.allow_mcch() {
            self.mcch_chan_alloc_sent_this_frame = false;
        }
        // TS1 comes round once per frame: age the packet data channel holds.
        if self.cur_dltime.add_timeslots(MACSCHED_TX_AHEAD as i32).t == 1 && !self.pdch_ms.is_empty() {
            self.pdch_age_one_frame();
        }

        // We finalize a FUTURE slot: cur_ts plus some number of timeslots
        let ts = self.cur_dltime.add_timeslots(MACSCHED_TX_AHEAD as i32);
        self.switch_air_at(ts);
        self.dl_built_this_tick = true;
        let carrier_num = self.carrier_num;
        self.precomps.mac_sync.time = ts;
        let (hyperframe, sck_vn) = sysinfo_key_field(self.cipher.as_deref(), ts);
        for sysinfo in [&mut self.precomps.mac_sysinfo1, &mut self.precomps.mac_sysinfo2] {
            sysinfo.hyperframe_number = hyperframe;
            sysinfo.cck_id = sck_vn;
        }

        let dl_circuit_active = self.circuits.is_active(Direction::Dl, self.carrier_num, ts.t) && ts.f != 18;
        let ul_circuit_active = self.circuits.is_active(Direction::Ul, self.carrier_num, ts.t) && ts.f != 18;

        // During hangtime we stop sending traffic frames and switch to signalling mode.
        // Keep traffic mode while FACCH/stealing is still queued for delivery.
        let hang_effective = if self.supports_assigned_traffic_ts(ts.t) {
            self.is_hangtime_effective(ts.t)
        } else {
            false
        };

        let dl_is_traffic = dl_circuit_active && !hang_effective;
        // Preempt UL-watch: keep decoding UL voice while DL hangtime holds AssignedControl.
        // A slot granted to a radio carries its signalling (SCH/F, clause 23.5.2), never speech:
        // decoding it as TCH would swallow the radio's MAC-END and count it as uplink voice.
        let ul_is_traffic = ul_circuit_active
            && (!hang_effective || self.force_ul_traffic_decode(ts.t))
            && !self.ul_slot_is_reserved(ts);

        // Build the block for this timeslot with anything scheduled (traffic or signalling)
        // For traffic timeslots, also check for FACCH/stealing (STCH half-slot)
        let ul_phy = if ul_is_traffic { PhysicalChannel::Tp } else { PhysicalChannel::Cp };

        let mut elem = if dl_is_traffic {
            let (tch_buf, stch_opt, stch2_opt) = self.dl_build_traffic_block(ts);

            if let (Some(stch_buf), Some(stch2_buf)) = (&stch_opt, stch2_opt) {
                let stch_buf = stch_buf.clone();
                tracing::info!(
                    "finalize_ts_for_tick: FACCH stealing both half slots on ts {} (stch={} + {} bits)",
                    ts.t,
                    stch_buf.get_len(),
                    stch2_buf.get_len()
                );
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::Stch,
                        mac_block: stch_buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::Stch,
                        mac_block: stch2_buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            } else if let Some(stch_buf) = stch_opt {
                tracing::info!(
                    "finalize_ts_for_tick: FACCH stealing on ts {} (stch={} bits, tch={} bits)",
                    ts.t,
                    stch_buf.get_len(),
                    tch_buf.get_len()
                );
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::Stch,
                        mac_block: stch_buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::TchS,
                        mac_block: tch_buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            } else {
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::TchS,
                        mac_block: tch_buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: None,
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            }
        } else {
            let shared_queue = self.pdch_choose_for_slot(ts);
            if self.is_pdch(ts.t) {
                self.pdch_grant_capacity(ts);
            }
            self.dl_integrate_sched_elems_for_timeslot(ts);

            let buf = self.dl_build_block_from_signalling_schedule(ts);
            if let Some((home, held)) = shared_queue {
                self.pdch_put_back(ts, home, held);
            }
            if let Some(buf) = buf {
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::SchF,
                        mac_block: buf,
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: None,
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            } else if hang_effective && dl_circuit_active {
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::SchF,
                        mac_block: self.generate_hangtime_idle_schf(),
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: None,
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            } else if !emit_bcch {
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: Some(TmvUnitdataReq {
                        logical_channel: LogicalChannel::SchF,
                        mac_block: self.generate_hangtime_idle_schf(),
                        scrambling_code: self.scrambling_code,
                    }),
                    blk2: None,
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            } else {
                TmvUnitdataReqSlot {
                    carrier_num,
                    ts,
                    blk1: None,
                    blk2: None,
                    bbk: None,
                    ul_phy_chan: ul_phy,
                }
            }
        };

        // Sanity check: frame 18 should not carry user blocks
        if elem.blk1.is_some() && emit_bcch {
            assert!(ts.f != 18, "frame 18 shouldn't have blk1 set");
        }

        // Construct the BBK block to reflect UL/DL usage
        assert!(elem.bbk.is_none(), "BBK block already set");
        elem.bbk = Some(self.generate_bbk_block(ts));

        // tracing::trace!("finalize_ts_for_tick: have {}{}{}",
        //     if elem.bbk.is_some() { "bbk " } else { "" },
        //     if elem.blk1.is_some() { "blk1 " } else { "" },
        //     if elem.blk2.is_some() { "blk2 " } else { "" });

        // Populate blk1 if empty: BSCH on frame 18, SCH/HD on other frames
        if elem.blk1.is_none() {
            elem.blk1 = Some(self.generate_default_blks(ts));
        };

        // Check if second block may still be populated (blk1 is half-slot and blk2 is None)
        let blk1_lchan = elem.blk1.as_ref().unwrap().logical_channel;

        if blk1_lchan == LogicalChannel::Stch {
            // FACCH/Stealing: blk1 = STCH signaling, blk2 = TCH speech (already set above)
            assert!(elem.blk2.is_some(), "STCH blk1 must have blk2 (TCH half-slot)");
        } else if elem.blk2.is_none() && (blk1_lchan == LogicalChannel::Bsch || blk1_lchan == LogicalChannel::SchHd) {
            // Populate blk2 with SYSINFO if blk1 is half-slot (not STCH)
            // Check blk1 is indeed short (124 for half-slot or 60 for SYNC)
            assert!(elem.blk1.as_ref().unwrap().mac_block.get_len() <= 124);

            let mut buf = BitBuffer::new(124);

            // Write MAC-SYSINFO (alternating sysinfo1/sysinfo2), followed by MLE-SYSINFO.
            // Alternate by FRAME number, not timeslot: the MCCH (and thus almost every BNCH on a
            // single-carrier cell) is always timeslot 1, so a `ts.t % 2` rotation only ever emitted
            // sysinfo1 (default-definition) and NEVER sysinfo2 — the extended-services broadcast that
            // carries the Security Information Element (security class + SCK number). Radios that
            // require that element to confirm a class-2 cell (e.g. Hytera) then never engage SCK
            // encryption. Keying on `ts.f` broadcasts the security element on ~half of all BNCH slots.
            // A cell without air interface encryption keeps the rotation it always had (see
            // `sysinfo_with_ext_services`).
            if !sysinfo_with_ext_services(ts, self.precomps.mle_sysinfo.bs_service_details.aie_service) {
                self.precomps.mac_sysinfo1.to_bitbuf(&mut buf);
            } else {
                self.precomps.mac_sysinfo2.to_bitbuf(&mut buf);
            }
            self.precomps.mle_sysinfo.to_bitbuf(&mut buf);

            elem.blk2 = Some(TmvUnitdataReq {
                logical_channel: LogicalChannel::Bnch,
                mac_block: buf,
                scrambling_code: self.scrambling_code,
            })
        } else if elem.blk2.is_none() {
            // Full-slot block (TCH or SCH/F): just verify it fills both half slots
            assert!(
                elem.blk1.as_ref().unwrap().mac_block.get_len() >= 268,
                "blk1 should be full-slot but is too short"
            );
        }

        assert!(elem.bbk.is_some(), "BBK block is not set, this should not happen");
        assert!(elem.blk1.is_some(), "blk1 block is not set, this should not happen");

        // If signalling channels are here, and there is spare room, we need to close them with a Null pdu
        elem.blk1 = self.try_add_null_pdus(elem.blk1);
        elem.blk2 = self.try_add_null_pdus(elem.blk2);

        // Move all BitBuffer positions to the start of the window
        elem.bbk.as_mut().unwrap().mac_block.seek(0);
        elem.blk1.as_mut().unwrap().mac_block.seek(0);
        if let Some(blk2) = elem.blk2.as_mut() {
            blk2.mac_block.seek(0);
        }

        // tracing::warn!("start finalize");
        // self.dump_ul_schedule_full(true);

        // Clear UL schedule for this timeslot. Releasing the usage_marker
        // alongside ul1/ul2 keeps the marker pool from leaking — once both
        // slots of a reservation have been consumed, the marker is free to
        // be re-issued. (If a reservation extends over multiple frames this
        // gets called once per consumed slot pair, which is correct.)
        self.clear_ul_schedule_for_tx_time(ts);
        self.pdch_release_leaving(ts.t);

        // tracing::warn!("end finalize");
        // self.dump_ul_schedule_full(true);

        // We now have our bbk, blk1 and (optional) blk2
        Some(elem)
    }

    fn generate_bbk_block(&self, ts: TdmaTime) -> TmvUnitdataReq {
        let (ul_traffic_usage, dl_traffic_usage) = if ts.f == 18 {
            (None, None)
        } else {
            (
                self.circuits.get_usage(Direction::Ul, self.carrier_num, ts.t),
                self.circuits.get_usage(Direction::Dl, self.carrier_num, ts.t),
            )
        };

        // Generate BBK block
        let mut aach_bb = BitBuffer::new(14);
        if ts.f != 18 {
            let mut aach = AccessAssign::default();

            match ts.t {
                1 => {
                    if self.mcch_timeslot() == Some(ts.t) {
                        // TS1 (MCCH) DL is always CommonControl — that doesn't
                        // change for individual reservations.
                        aach.dl_usage = AccessAssignDlUsage::CommonControl;

                        let ul_usage_for_slot = self.ul_get_usage(ts);
                        match ul_usage_for_slot {
                            AccessAssignUlUsage::Traffic(_) => {
                                aach.ul_usage = ul_usage_for_slot;
                            }
                            _ => {
                                aach.ul_usage = AccessAssignUlUsage::CommonOnly;
                                aach.f1_af1 = Some(AccessField {
                                    access_code: 0,
                                    base_frame_len: 4,
                                });
                                aach.f2_af2 = Some(AccessField {
                                    access_code: 0,
                                    base_frame_len: 4,
                                });
                            }
                        }
                    } else {
                        let in_hangtime = self.supports_assigned_traffic_ts(ts.t) && self.hangtime[ts.t as usize - 1];

                        if in_hangtime && (dl_traffic_usage.is_some() || ul_traffic_usage.is_some()) {
                            aach.dl_usage = AccessAssignDlUsage::AssignedControl;
                            aach.ul_usage = AccessAssignUlUsage::AssignedOnly;
                            aach.f2_af = Some(AccessField {
                                access_code: 0,
                                base_frame_len: 4,
                            });
                        } else {
                            aach.dl_usage = if let Some(usage) = dl_traffic_usage {
                                AccessAssignDlUsage::Traffic(usage)
                            } else {
                                AccessAssignDlUsage::Unallocated
                            };
                            aach.ul_usage = if let Some(usage) = ul_traffic_usage {
                                AccessAssignUlUsage::Traffic(usage)
                            } else {
                                AccessAssignUlUsage::Unallocated
                            };
                        }
                    }
                }
                2..=4 => {
                    // Additional channels (TS2..TS4).
                    // Normal operation: Traffic(usage) when a circuit is active, else Unallocated.
                    // Hangtime: immediately switch AACH to AssignedControl so radios
                    // detect the end of traffic in the same frame as D-TX CEASED.
                    // The timeslot may still be in traffic mode (for STCH delivery) but
                    // the AACH reflects the new channel state.
                    let in_hangtime = (2..=4).contains(&ts.t) && self.hangtime[ts.t as usize - 1];
                    // Packet data channel: an assigned control channel with no circuit behind it.
                    // A circuit on the slot always takes precedence.
                    let is_pdch = self.is_pdch(ts.t) && dl_traffic_usage.is_none() && ul_traffic_usage.is_none();

                    if is_pdch || (in_hangtime && (dl_traffic_usage.is_some() || ul_traffic_usage.is_some())) {
                        aach.dl_usage = AccessAssignDlUsage::AssignedControl;
                        // AssignedOnly (Header 2) allows random access for MSs on
                        // the assigned channel while blocking common control MSs.
                        aach.ul_usage = AccessAssignUlUsage::AssignedOnly;
                        // Slots granted on a packet data channel are marked as reserved, which keeps
                        // the other MSs there from random access in them (clause 23.5.2.2.7).
                        aach.f2_af = Some(AccessField {
                            access_code: 0,
                            base_frame_len: if is_pdch && self.ul_slot_is_reserved(ts) { 0 } else { 4 },
                        });
                    } else {
                        aach.dl_usage = if let Some(usage) = dl_traffic_usage {
                            AccessAssignDlUsage::Traffic(usage)
                        } else {
                            AccessAssignDlUsage::Unallocated
                        };
                        aach.ul_usage = if let Some(usage) = ul_traffic_usage {
                            AccessAssignUlUsage::Traffic(usage)
                        } else {
                            AccessAssignUlUsage::Unallocated
                        };
                    }
                }
                _ => {
                    tracing::error!("UMAC: generate_bbk_block: invalid timeslot {} (expected 1-4)", ts.t);
                    return TmvUnitdataReq {
                        logical_channel: LogicalChannel::Aach,
                        mac_block: BitBuffer::new(14),
                        scrambling_code: self.scrambling_code,
                    };
                }
            }

            aach.to_bitbuf(&mut aach_bb);
        } else {
            // Fr18
            assert!(ul_traffic_usage.is_none() && dl_traffic_usage.is_none());
            let aach = if self.allow_common_control_aach() {
                AccessAssignFr18 {
                    ul_usage: AccessAssignUlUsage::CommonOnly,
                    f1_af1: Some(AccessField {
                        access_code: 0,
                        base_frame_len: 1,
                    }),
                    f2_af2: Some(AccessField {
                        access_code: 0,
                        base_frame_len: 0,
                    }),
                    ..Default::default()
                }
            } else {
                AccessAssignFr18 {
                    ul_usage: AccessAssignUlUsage::AssignedOnly,
                    f1_af1: Some(AccessField {
                        access_code: 0,
                        base_frame_len: 0,
                    }),
                    f2_af2: Some(AccessField {
                        access_code: 0,
                        base_frame_len: 0,
                    }),
                    ..Default::default()
                }
            };
            // TODO FIXME: Access field defaults are possibly not great
            aach.to_bitbuf(&mut aach_bb);
        }

        TmvUnitdataReq {
            logical_channel: LogicalChannel::Aach,
            mac_block: aach_bb,
            scrambling_code: self.scrambling_code,
        }
    }

    /// True while an MS may still listen to packet data on this timeslot, also shortly after the last
    /// one was released.
    fn pdch_has_listeners(&self, ts: u8) -> bool {
        self.pdch_ms.iter().any(|m| m.occupies(ts))
    }

    fn generate_default_blks(&self, ts: TdmaTime) -> TmvUnitdataReq {
        // An MS on an assigned channel does not receive the AACH in a slot with BSCH, except for the
        // one in frame 18 that is mandatory on every channel (TS 100 392-2 clause 9.5.1b, note). Each
        // such slot counts as a downlink failure (clause 23.7.3.1.1.3), and after about 3 s without
        // signalling the MS gives the channel up. So an idle slot of the packet data channel is a
        // normal burst: null PDUs in frames 1 to 17, and SCH/HD with the BNCH in frame 18.
        if self.pdch_has_listeners(ts.t) {
            if ts.f != 18 {
                return TmvUnitdataReq {
                    logical_channel: LogicalChannel::SchF,
                    mac_block: self.generate_hangtime_idle_schf(),
                    scrambling_code: self.scrambling_code,
                };
            }
            if (ts.m + ts.t) % 4 != 3 {
                let mut buf = BitBuffer::new(SCH_HD_CAP);
                MacResource::null_pdu().to_bitbuf(&mut buf);
                return TmvUnitdataReq {
                    logical_channel: LogicalChannel::SchHd,
                    mac_block: buf,
                    scrambling_code: self.scrambling_code,
                };
            }
        }
        match (ts.f, ts.t) {
            (1..=17, 1) => {
                // Primary TS1 alternates between SCH/HD+BNCH and SCH/F null.
                // Secondary BCCH/no-MCCH carriers never advertise MCCH, so TS1 stays
                // on the BCCH-style SCH/HD+BNCH form instead of emitting SCH/F nulls.
                if !self.allow_mcch() || ts.f % 2 == 0 {
                    let mut buf1 = BitBuffer::new(SCH_HD_CAP);
                    let blk1 = MacResource::null_pdu();
                    blk1.to_bitbuf(&mut buf1);
                    TmvUnitdataReq {
                        logical_channel: LogicalChannel::SchHd,
                        mac_block: buf1,
                        scrambling_code: self.scrambling_code,
                    }
                } else {
                    let mut buf = BitBuffer::new(SCH_F_CAP);
                    let blk = MacResource::null_pdu();
                    blk.to_bitbuf(&mut buf);
                    TmvUnitdataReq {
                        logical_channel: LogicalChannel::SchF,
                        mac_block: buf,
                        scrambling_code: self.scrambling_code,
                    }
                }
            }
            (1..=17, 2..=4) | (18, _) => {
                // SYNC + SYSINFO (added later)
                let mut buf = BitBuffer::new(60);
                self.precomps.mac_sync.to_bitbuf(&mut buf);
                self.precomps.mle_sync.to_bitbuf(&mut buf);
                TmvUnitdataReq {
                    logical_channel: LogicalChannel::Bsch,
                    mac_block: buf,
                    scrambling_code: scrambler::SCRAMB_INIT,
                }
            }
            _ => unreachable!("BUG: unhandled match variant -- should never be reached"), // never happens
        }
    }

    pub fn dump_ul_schedule(&self, skip_empty: bool) {
        let ts = self.cur_dltime;
        tracing::info!("Dumping uplink schedule for {}:", ts);
        for dist in 0..MACSCHED_NUM_FRAMES - 1 {
            let ts = ts.add_timeslots(dist as i32 * 4);
            let index = self.ul_ts_to_sched_index(&ts);
            let elem = &self.ulsched[ts.t as usize - 1][index];
            if skip_empty && elem.ul1.is_none() && elem.ul2.is_none() {
                continue;
            }
            tracing::info!("  Schedule {}: {:?}", ts, elem);
        }
    }

    pub fn dump_ul_schedule_full(&self, skip_empty: bool) {
        tracing::info!("Dumping uplink schedule for {}:", self.cur_dltime);

        for dist in 0..MACSCHED_NUM_FRAMES - 1 {
            let ts = self.cur_dltime.add_timeslots(dist as i32 * 4);
            let index = self.ul_ts_to_sched_index(&ts);
            if skip_empty
                && self.ulsched[0][index].ul1.is_none()
                && self.ulsched[0][index].ul2.is_none()
                && self.ulsched[1][index].ul1.is_none()
                && self.ulsched[1][index].ul2.is_none()
                && self.ulsched[2][index].ul1.is_none()
                && self.ulsched[2][index].ul2.is_none()
                && self.ulsched[3][index].ul1.is_none()
                && self.ulsched[3][index].ul2.is_none()
            {
                continue;
            }
            tracing::info!(
                "  Schedule {}: ({} / {})  ({} / {})  ({} / {})  ({} / {})",
                ts,
                self.ulsched[0][index].ul1.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[0][index].ul2.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[1][index].ul1.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[1][index].ul2.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[2][index].ul1.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[2][index].ul2.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[3][index].ul1.map_or("-".to_string(), |v| v.to_string()),
                self.ulsched[3][index].ul2.map_or("-".to_string(), |v| v.to_string())
            );
        }
    }

    pub fn dump_dl_queue(&self) {
        tracing::info!("Dumping downlink queue:");
        for (index, elem) in self.dltx_queues.iter().enumerate() {
            for e in elem {
                tracing::trace!("  ts[{}] {:?}", index, e);
            }
        }
    }
}

#[cfg(test)]
#[path = "sc3_reentry_tests.rs"]
mod sc3_reentry_tests;

#[cfg(test)]
mod tests {

    use tetra_core::{
        address::{SsiType, TetraAddress},
        debug::setup_logging_default,
    };

    use tetra_pdus::{
        mle::{
            fields::bs_service_details::BsServiceDetails,
            pdus::{d_mle_sync::DMleSync, d_mle_sysinfo::DMleSysinfo},
        },
        umac::{
            enums::sysinfo_opt_field_flag::SysinfoOptFieldFlag,
            fields::{
                sysinfo_default_def_for_access_code_a::SysinfoDefaultDefForAccessCodeA, sysinfo_ext_services::SysinfoExtendedServices,
            },
            pdus::{access_assign::AccessAssign, mac_sync::MacSync, mac_sysinfo::MacSysinfo},
        },
    };
    use tetra_saps::lcmc::enums::ul_dl_assignment::UlDlAssignment;

    use super::*;

    #[test]
    fn traffic_slot_encryption_follows_its_allocation() {
        let aie = tetra_config::bluestation::CfgAie {
            class3: None,
        enabled: true,
            ksg: 1,
            sckn: 1,
            sck: tetra_config::bluestation::CipherKey([7; 10]),
            sck_vn: 0,
            clear_groups: vec![],
        };
        let mut sched = get_testing_slotter();
        let t = TdmaTime { t: 2, f: 1, m: 1, h: 0 };
        sched.set_tch_encrypted(2, true);
        assert!(sched.tch_kss(2, t, false).is_none(), "no cipher: never encrypted");
        sched.set_cipher(Some(std::sync::Arc::new(crate::aie::cipher::CellCipher::new(&aie, &[sched.carrier_num()], 1, 1))));
        sched.set_tch_encrypted(2, true);
        assert!(sched.tch_kss(2, t, false).is_some());
        assert!(sched.tch_kss(3, t, false).is_none());
        sched.set_tch_encrypted(2, false);
        assert!(sched.tch_kss(2, t, false).is_none());
    }

    fn test_aie() -> tetra_config::bluestation::CfgAie {
        tetra_config::bluestation::CfgAie {
            class3: None,
            enabled: true,
            ksg: 1,
            sckn: 1,
            sck: tetra_config::bluestation::CipherKey([7; 10]),
            sck_vn: 0,
            clear_groups: vec![],
        }
    }

    fn facch_pdu(encryption_mode: u8) -> MacResource {
        MacResource {
            fill_bits: false,
            pos_of_grant: 0,
            encryption_mode,
            random_access_flag: false,
            length_ind: 0,
            addr: Some(TetraAddress::issi(2320972)),
            event_label: None,
            usage_marker: None,
            power_control_element: None,
            slot_granting_element: None,
            chan_alloc_element: None,
        }
    }

    fn pattern_sdu(len: usize) -> BitBuffer {
        let mut sdu = BitBuffer::new(len);
        for i in 0..len {
            sdu.write_bit(((i * 7 + 3) % 5 < 2) as u8);
        }
        sdu.seek(0);
        sdu
    }

    /// FACCH to an encrypted radio (lx-dxb, TS 100 392-7): built in the slot it goes out in, the
    /// address replaced by its ESI (clause 4.2.6), the TM-SDU XORed with that slot's key stream
    /// from KSS(0), and for a PDU over both halves the MAC-END from KSS(216) (clause 6.4.1,
    /// table 6.4 "STCH+STCH"); header and fill bits clear (clauses 6.4.0, 6.7.1.2).
    #[test]
    fn ciphered_facch_uses_the_key_stream_of_its_slot() {
        let mut sched = get_testing_slotter();
        let cipher = std::sync::Arc::new(crate::aie::cipher::CellCipher::new(&test_aie(), &[sched.carrier_num()], 1, 1));
        sched.set_cipher(Some(cipher.clone()));
        let t = TdmaTime { t: 2, f: 3, m: 5, h: 0 };
        let kss = cipher.kss(sched.carrier_num(), t, false);
        let mode = cipher.encryption_mode();

        for (sdu_len, two_blocks) in [(40, false), (150, true)] {
            let (clear1, clear2) = build_stch(facch_pdu(mode), &mut pattern_sdu(sdu_len), None, None).expect("fits one slot");
            assert_eq!(clear2.is_some(), two_blocks);
            sched.dl_enqueue_stealing_ciphered(2, facch_pdu(mode), pattern_sdu(sdu_len), None, None);
            let (_, stch1, stch2) = sched.dl_build_traffic_block(t);
            let (enc1, enc2) = (stch1.expect("block 1"), stch2);
            assert_eq!(enc2.is_some(), two_blocks);

            let mut b = BitBuffer::from_bitstr(&enc1.to_bitstr());
            let hdr = MacResource::from_bitbuf(&mut b).expect("MAC-RESOURCE parses");
            assert_eq!(hdr.addr.unwrap().ssi, cipher.esi(2320972), "ESI instead of the ISSI");
            assert_eq!(hdr.encryption_mode, mode);
            let hdr_len = b.get_pos();
            let payload = if two_blocks { 124 - hdr_len } else { sdu_len };
            let enc_str = enc1.to_bitstr();
            assert_ne!(enc_str[hdr_len..hdr_len + payload], clear1.to_bitstr()[hdr_len..hdr_len + payload], "encrypted");
            let mut dec = BitBuffer::from_bitstr(&enc_str);
            kss.apply(&mut dec, hdr_len, payload, 0);
            assert_eq!(dec.to_bitstr()[hdr_len..hdr_len + payload], clear1.to_bitstr()[hdr_len..hdr_len + payload]);
            assert_eq!(enc_str[hdr_len + payload..], clear1.to_bitstr()[hdr_len + payload..], "fill bits clear");

            if let (Some(enc2), Some(clear2)) = (enc2, clear2) {
                const END_HDR: usize = 13;
                let rest = sdu_len - payload;
                assert_eq!(enc2.to_bitstr()[..END_HDR], clear2.to_bitstr()[..END_HDR], "MAC-END header clear");
                let mut dec2 = BitBuffer::from_bitstr(&enc2.to_bitstr());
                kss.apply(&mut dec2, END_HDR, rest, crate::aie::cipher::SECOND_HALF_SLOT_KSS_OFFSET);
                assert_eq!(dec2.to_bitstr(), clear2.to_bitstr(), "second half slot from KSS(216)");
                let mut wrong = BitBuffer::from_bitstr(&enc2.to_bitstr());
                kss.apply(&mut wrong, END_HDR, rest, 0);
                assert_ne!(wrong.to_bitstr(), clear2.to_bitstr());
            }
        }
    }

    /// An encrypted FACCH PDU is never sent in clear: without a cipher it is dropped.
    #[test]
    fn ciphered_facch_without_a_cipher_is_not_sent() {
        let mut sched = get_testing_slotter();
        sched.dl_enqueue_stealing_ciphered(2, facch_pdu(0b10), pattern_sdu(40), None, None);
        let (_, stch1, stch2) = sched.dl_build_traffic_block(TdmaTime { t: 2, f: 3, m: 5, h: 0 });
        assert!(stch1.is_none() && stch2.is_none());
        assert!(sched.dltx_queues[1].is_empty());
    }

    #[test]
    fn sysinfo_alternates_hyperframe_and_sck_vn_on_a_class2_cell() {
        let aie = tetra_config::bluestation::CfgAie {
            class3: None,
        enabled: true,
            ksg: 1,
            sckn: 1,
            sck: tetra_config::bluestation::CipherKey([0; 10]),
            sck_vn: 0x1234,
            clear_groups: vec![],
        };
        let cipher = crate::aie::cipher::CellCipher::new(&aie, &[1521], 1, 1);
        let t = |m| TdmaTime { t: 1, f: 18, m, h: 77 };
        assert_eq!(sysinfo_key_field(None, t(4)), (Some(77), None), "clear cell: always the hyperframe");
        assert_eq!(sysinfo_key_field(Some(&cipher), t(3)), (Some(77), None));
        assert_eq!(sysinfo_key_field(Some(&cipher), t(4)), (None, Some(0x1234)));
    }

    /// A security class change saved at run time: SYSINFO and the cipher switch on the downlink
    /// slot named in D-CK CHANGE DEMAND, not before (EN 300 392-7 clause 4.5.5.6).
    #[test]
    fn a_planned_security_change_switches_broadcast_and_cipher_on_its_slot() {
        use tetra_config::bluestation::{CfgAie, CipherKey};
        let aie = CfgAie { enabled: true, ksg: 1, sck: CipherKey([7; 10]), sckn: 3, sck_vn: 9, clear_groups: vec![], class3: None };
        let mut sched = get_testing_slotter();
        sched.precomps.mac_sysinfo2.ext_services = Some(crate::aie::sysinfo_security(None).1);
        let mut next = sched.precomps.clone();
        next.mac_sysinfo2.ext_services = Some(crate::aie::sysinfo_security(Some(&aie)).1);
        let cipher = std::sync::Arc::new(crate::aie::cipher::CellCipher::new(&aie, &[sched.carrier_num()], 1, 1));
        let at = TdmaTime { t: 1, f: 1, m: 8, h: 5 };
        sched.set_next_air(Some((at, next, Some(cipher))));
        let built = |sched: &mut BsChannelScheduler, dl: TdmaTime| {
            sched.set_dl_time(dl);
            let _ = sched.finalize_ts_for_tick();
            (sched.precomps.mac_sysinfo2.ext_services.as_ref().unwrap().class2_supported, sched.cipher.is_some())
        };
        // The slot built at dl time t is t + MACSCHED_TX_AHEAD.
        let ahead = MACSCHED_TX_AHEAD as i32;
        assert_eq!(built(&mut sched, at.add_timeslots(-1 - ahead)), (false, false), "class 1 up to the slot before");
        assert_eq!(built(&mut sched, at.add_timeslots(-ahead)), (true, true), "class 2 from the announced slot");
        assert!(sched.next_air.is_none());
    }

    #[test]
    fn sc3_group_speech_keeps_cck_downlink_and_switches_uplink_dck_on_floor_change() {
        use tetra_config::bluestation::{SharedConfig, CipherKey, CfgAie, CfgClass3};
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../../example_config/config.toml")).unwrap();
        let shared = SharedConfig::from_parts(cfg,None);
        shared.state_write().sc3_dcks.insert(100,CipherKey([0x11;10]));
        shared.state_write().sc3_dcks.insert(101,CipherKey([0x22;10]));
        let aie = CfgAie { enabled: true, ksg: 2, sck: CipherKey([0;10]), sckn: 1, sck_vn: 0, clear_groups: vec![],
            class3: Some(CfgClass3 { cck: CipherKey([0x33;10]), cck_id: 42 }) };
        let mut sched = get_testing_slotter();
        let cipher = std::sync::Arc::new(crate::aie::cipher::CellCipher::new(&aie,&[sched.carrier_num()],1,1).with_config(shared));
        let t = TdmaTime { t: 2, f: 3, m: 4, h: 5 };
        sched.set_cipher(Some(cipher.clone())); sched.set_tch_encrypted(2,true);
        sched.set_tch_address(2,TetraAddress::new(900,tetra_core::SsiType::Gssi));
        sched.set_tch_address(2,TetraAddress::issi(100));
        let dl = sched.tch_kss(2,t,false).unwrap();
        assert_eq!(dl,crate::aie::cipher::tch_s_kss_codec_order(&cipher.kss(sched.carrier_num(),t,false)));
        let first = sched.tch_kss(2,t,true).unwrap();
        sched.set_tch_speaker(2,Some(101));
        assert_ne!(first,sched.tch_kss(2,t,true).unwrap());
        assert_eq!(dl,sched.tch_kss(2,t,false).unwrap());
        sched.set_tch_speaker(2,None); assert!(sched.tch_kss(2,t,true).is_none());
        assert_eq!(sysinfo_key_field(Some(&cipher),t),(None,Some(42)));
        sched.set_tch_encrypted(2,false);
        assert!(sched.tch_kss(2,t,false).is_none());
        assert!(sched.tch_dl_address[1].is_none());
    }

    pub fn get_testing_slotter() -> BsChannelScheduler {
        let _guard = setup_logging_default(None);
        let ext_services = SysinfoExtendedServices {
            auth_required: false,
            class1_supported: true,
            class2_supported: true,
            class3_supported: false,
            sck_n: Some(0),
            dck_retrieval_during_cell_select: None,
            dck_retrieval_during_cell_reselect: None,
            linked_gck_crypto_periods: None,
            short_gck_vn: None,
            sdstl_addressing_method: 2,
            gck_supported: false,
            section: 0,
            section_data: 0,
        };

        let def_access = SysinfoDefaultDefForAccessCodeA {
            imm: 8,
            wt: 5,
            nu: 5,
            fl_factor: false,
            ts_ptr: 0,
            min_pdu_prio: 0,
        };

        let sysinfo1 = MacSysinfo {
            main_carrier: 1001,
            freq_band: 4,
            freq_offset_index: 0,
            duplex_spacing: 0,
            reverse_operation: false,
            num_of_csch: 0,
            ms_txpwr_max_cell: 5,
            rxlev_access_min: 3,
            access_parameter: 7,
            radio_dl_timeout: 3,
            cck_id: None,
            hyperframe_number: Some(0),
            option_field: SysinfoOptFieldFlag::DefaultDefForAccCodeA,
            ts_common_frames: None,
            default_access_code: Some(def_access),
            ext_services: None,
        };

        let sysinfo2 = MacSysinfo {
            main_carrier: sysinfo1.main_carrier,
            freq_band: sysinfo1.freq_band,
            freq_offset_index: sysinfo1.freq_offset_index,
            duplex_spacing: sysinfo1.duplex_spacing,
            reverse_operation: sysinfo1.reverse_operation,
            num_of_csch: sysinfo1.num_of_csch,
            ms_txpwr_max_cell: sysinfo1.ms_txpwr_max_cell,
            rxlev_access_min: sysinfo1.rxlev_access_min,
            access_parameter: sysinfo1.access_parameter,
            radio_dl_timeout: sysinfo1.radio_dl_timeout,
            cck_id: sysinfo1.cck_id,
            hyperframe_number: sysinfo1.hyperframe_number,
            option_field: SysinfoOptFieldFlag::ExtServicesBroadcast,
            ts_common_frames: None,
            default_access_code: None,
            ext_services: Some(ext_services),
        };

        let mle_sysinfo_pdu = DMleSysinfo {
            location_area: 2,
            subscriber_class: 65535, // All subscriber classes allowed
            bs_service_details: BsServiceDetails {
                registration: true,
                deregistration: true,
                priority_cell: false,
                no_minimum_mode: true,
                migration: false,
                system_wide_services: true,
                voice_service: true,
                circuit_mode_data_service: false,
                sndcp_service: false,
                aie_service: false,
                advanced_link: false,
            },
        };

        let mac_sync_pdu = MacSync {
            system_code: 1,
            colour_code: 1,
            time: TdmaTime::default(),
            sharing_mode: 0, // Continuous transmission
            ts_reserved_frames: 0,
            u_plane_dtx: false,
            frame_18_ext: false,
        };

        let mle_sync_pdu = DMleSync {
            mcc: 204,
            mnc: 1337,
            neighbor_cell_broadcast: 2,
            cell_load_ca: 0,
            late_entry_supported: true,
        };

        let precomps = PrecomputedUmacPdus {
            mac_sysinfo1: sysinfo1,
            mac_sysinfo2: sysinfo2,
            mle_sysinfo: mle_sysinfo_pdu,
            mac_sync: mac_sync_pdu,
            mle_sync: mle_sync_pdu,
        };

        let mut sched = BsChannelScheduler::new(1, precomps);
        sched.set_dl_time(TdmaTime::default().add_timeslots(2));
        sched
    }

    fn get_testing_secondary_scheduler() -> BsChannelScheduler {
        let mut sched = get_testing_slotter();
        sched.set_carrier_num(1002);
        sched.set_downlink_mode(CarrierDownlinkMode::SecondaryBcchNoMcch);
        sched
    }

    fn test_circuit(direction: Direction, ts: u8) -> Circuit {
        Circuit {
            direction,
            carrier_num: 1001,
            peer_carrier_num: None,
            ts,
            peer_ts: None,
            usage: 4,
            circuit_mode: tetra_saps::control::enums::circuit_mode_type::CircuitModeType::TchS,
            speech_service: Some(0),
            etee_encrypted: false,
            dl_media_source: CircuitDlMediaSource::LocalLoopback,
        }
    }

    fn test_circuit_on_carrier(direction: Direction, carrier_num: u16, ts: u8) -> Circuit {
        Circuit {
            direction,
            carrier_num,
            peer_carrier_num: None,
            ts,
            peer_ts: None,
            usage: 4,
            circuit_mode: tetra_saps::control::enums::circuit_mode_type::CircuitModeType::TchS,
            speech_service: Some(0),
            etee_encrypted: false,
            dl_media_source: CircuitDlMediaSource::LocalLoopback,
        }
    }

    #[test]
    fn test_secondary_idle_ts1_emits_broadcast_not_idle_schf_only() {
        let mut sched = get_testing_secondary_scheduler();
        sched.set_dl_time(TdmaTime { t: 4, f: 2, m: 1, h: 0 });

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");

        assert_eq!(slot.carrier_num, 1002);
        assert_eq!(slot.ts.t, 1);
        assert_eq!(slot.blk1.as_ref().expect("blk1").logical_channel, LogicalChannel::SchHd);
        assert_eq!(slot.blk2.as_ref().expect("blk2").logical_channel, LogicalChannel::Bnch);
    }

    #[test]
    fn test_secondary_idle_ts2_emits_bsch_and_sysinfo() {
        let mut sched = get_testing_secondary_scheduler();
        sched.set_dl_time(TdmaTime { t: 1, f: 1, m: 1, h: 0 });

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");

        assert_eq!(slot.carrier_num, 1002);
        assert_eq!(slot.ts.t, 2);
        assert_eq!(slot.blk1.as_ref().expect("blk1").logical_channel, LogicalChannel::Bsch);
        assert_eq!(slot.blk2.as_ref().expect("blk2").logical_channel, LogicalChannel::Bnch);
    }

    #[test]
    fn test_secondary_sysinfo_keeps_primary_main_carrier() {
        let mut sched = get_testing_secondary_scheduler();
        sched.set_dl_time(TdmaTime { t: 4, f: 1, m: 1, h: 0 });

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");
        let mut bnch = slot.blk2.expect("secondary ts1 should have BNCH").mac_block;
        let sysinfo = MacSysinfo::from_bitbuf(&mut bnch).expect("BNCH should start with MAC-SYSINFO");

        assert_eq!(sysinfo.main_carrier, 1001);
    }

    #[test]
    fn test_secondary_ts1_aach_is_not_common_control_common_only() {
        let mut sched = get_testing_secondary_scheduler();
        sched.set_dl_time(TdmaTime { t: 4, f: 1, m: 1, h: 0 });

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");
        let mut bbk = slot.bbk.expect("bbk").mac_block;
        let aach = AccessAssign::from_bitbuf(&mut bbk).expect("AACH should parse");

        assert_eq!(aach.dl_usage, AccessAssignDlUsage::Unallocated);
        assert_eq!(aach.ul_usage, AccessAssignUlUsage::Unallocated);
    }

    #[test]
    fn test_primary_ts1_aach_remains_common_control_common_only() {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(TdmaTime { t: 4, f: 1, m: 1, h: 0 });

        let slot = sched.finalize_ts_for_tick();
        let mut bbk = slot.bbk.expect("bbk").mac_block;
        let aach = AccessAssign::from_bitbuf(&mut bbk).expect("AACH should parse");

        assert_eq!(aach.dl_usage, AccessAssignDlUsage::CommonControl);
        assert_eq!(aach.ul_usage, AccessAssignUlUsage::CommonOnly);
    }

    #[test]
    fn test_secondary_never_queues_mcch_messages_on_ts1() {
        let mut sched = get_testing_secondary_scheduler();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200699,
        };
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let grant = BasicSlotgrant {
            capacity_allocation: BasicSlotgrantCapAlloc::FirstSubslotGranted,
            granting_delay: BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity,
        };

        sched.dl_enqueue_tma_for_link(0, pdu, BitBuffer::new(0), None);
        sched.dl_enqueue_grant(1, addr, grant, None);
        sched.dl_enqueue_random_access_ack(1, addr);

        assert_eq!(sched.dltx_queues[0].len(), 0);
    }

    #[test]
    fn test_secondary_traffic_allocation_routes_to_traffic_slot_without_mcch() {
        let mut sched = get_testing_secondary_scheduler();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200699,
        };
        sched.create_circuit(Direction::Dl, test_circuit_on_carrier(Direction::Dl, 1002, 3));
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);

        sched.dl_enqueue_tma_for_link(3, pdu, BitBuffer::new(0), None);

        assert_eq!(sched.dltx_queues[0].len(), 0);
        assert_eq!(sched.dltx_queues[2].len(), 1);
    }

    #[test]
    fn test_secondary_facch_still_works_on_traffic_slot() {
        let mut sched = get_testing_secondary_scheduler();
        sched.create_circuit(Direction::Dl, test_circuit_on_carrier(Direction::Dl, 1002, 2));
        sched.set_dl_time(TdmaTime { t: 1, f: 1, m: 1, h: 0 });
        sched.dl_enqueue_stealing(2, BitBuffer::new(124), None);

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");

        assert_eq!(slot.carrier_num, 1002);
        assert_eq!(slot.ts.t, 2);
        assert_eq!(slot.blk1.as_ref().expect("blk1").logical_channel, LogicalChannel::Stch);
        assert_eq!(slot.blk2.as_ref().expect("blk2").logical_channel, LogicalChannel::TchS);
    }

    #[test]
    fn test_secondary_assigned_ts1_emits_traffic_and_non_common_aach() {
        let mut sched = get_testing_secondary_scheduler();
        sched.create_circuit(Direction::Dl, test_circuit_on_carrier(Direction::Dl, 1002, 1));
        sched.set_dl_time(TdmaTime { t: 4, f: 1, m: 1, h: 0 });

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");
        let mut bbk = slot.bbk.expect("bbk").mac_block;
        let aach = AccessAssign::from_bitbuf(&mut bbk).expect("AACH should parse");

        assert_eq!(slot.blk1.as_ref().expect("blk1").logical_channel, LogicalChannel::TchS);
        assert_eq!(aach.dl_usage, AccessAssignDlUsage::Traffic(4));
        assert_ne!(aach.dl_usage, AccessAssignDlUsage::CommonControl);
        assert_ne!(aach.ul_usage, AccessAssignUlUsage::CommonOnly);
    }

    #[test]
    fn test_secondary_assigned_ts1_can_deliver_facch_stealing() {
        let mut sched = get_testing_secondary_scheduler();
        sched.create_circuit(Direction::Dl, test_circuit_on_carrier(Direction::Dl, 1002, 1));
        sched.set_dl_time(TdmaTime { t: 4, f: 1, m: 1, h: 0 });
        sched.dl_enqueue_stealing(1, BitBuffer::new(124), None);

        let slot = sched.finalize_secondary_ts_for_tick().expect("secondary should emit");

        assert_eq!(slot.blk1.as_ref().expect("blk1").logical_channel, LogicalChannel::Stch);
        assert_eq!(slot.blk2.as_ref().expect("blk2").logical_channel, LogicalChannel::TchS);
    }

    #[test]
    fn test_halfslot_grants() {
        let mut sched = get_testing_slotter();
        let resreq = ReservationRequirement::Req1Subslot;
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 1234,
        };
        let grant1 = sched.ul_process_cap_req(1, addr, &resreq);
        tracing::info!("grant1: {:?}", grant1);
        assert!(grant1.is_some(), "ul_process_cap_req should return Some, but got None");

        sched.dump_ul_schedule(false);

        let u1 = sched.ul_get_usage(TdmaTime { t: 1, f: 1, m: 1, h: 0 });
        let u2 = sched.ul_get_usage(TdmaTime { t: 1, f: 2, m: 1, h: 0 });
        let u3 = sched.ul_get_usage(TdmaTime { t: 1, f: 3, m: 1, h: 0 });
        tracing::info!("usage ts 1/2/3: {:?}/{:?}/{:?}", u1, u2, u3);

        let cap_alloc1 = grant1.unwrap().0.capacity_allocation;
        assert_eq!(
            cap_alloc1,
            BasicSlotgrantCapAlloc::FirstSubslotGranted,
            "ul_process_cap_req should return FirstSubslotGranted, but got {:?}",
            cap_alloc1
        );
        let grant2 = sched.ul_process_cap_req(1, addr, &resreq);
        tracing::info!("grant2: {:?}", grant2);
        assert!(grant2.is_some(), "ul_process_cap_req should return Some, but got None");
        let cap_alloc2 = grant2.unwrap().0.capacity_allocation;
        assert_eq!(
            cap_alloc2,
            BasicSlotgrantCapAlloc::SecondSubslotGranted,
            "ul_process_cap_req should return SecondSubslotGranted, but got {:?}",
            cap_alloc2
        );

        sched.dump_ul_schedule(false);

        let u1 = sched.ul_get_usage(TdmaTime { t: 1, f: 1, m: 1, h: 0 });
        let u2 = sched.ul_get_usage(TdmaTime { t: 1, f: 2, m: 1, h: 0 });
        let u3 = sched.ul_get_usage(TdmaTime { t: 1, f: 3, m: 1, h: 0 });
        tracing::info!("usage ts 1/2/3: {:?}/{:?}/{:?}", u1, u2, u3);

        sched.dump_ul_schedule(false);
    }

    #[test]
    fn test_halfslot_and_fullslot_grant() {
        let mut sched = get_testing_slotter();
        let resreq1 = ReservationRequirement::Req1Subslot;
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 1234,
        };

        sched.dump_ul_schedule(true);
        let grant1 = sched.ul_process_cap_req(1, addr, &resreq1);
        tracing::info!("grant1: {:?}", grant1);

        let u1 = sched.ul_get_usage(TdmaTime { t: 1, f: 1, m: 1, h: 0 });
        let u2 = sched.ul_get_usage(TdmaTime { t: 1, f: 2, m: 1, h: 0 });
        let u3 = sched.ul_get_usage(TdmaTime { t: 1, f: 3, m: 1, h: 0 });
        tracing::info!("usage ts 1/2/3: {:?}/{:?}/{:?}", u1, u2, u3);

        assert!(grant1.is_some());
        let cap_alloc1 = grant1.unwrap().0.capacity_allocation;
        assert_eq!(cap_alloc1, BasicSlotgrantCapAlloc::FirstSubslotGranted);

        sched.dump_ul_schedule(true);
        let resreq2 = ReservationRequirement::Req3Slots;
        let Some((grant2, _marker)) = sched.ul_process_cap_req(1, addr, &resreq2) else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        tracing::info!("grant2: {:?}", grant2);
        sched.dump_ul_schedule(true);

        let u1 = sched.ul_get_usage(TdmaTime { t: 1, f: 1, m: 1, h: 0 });
        let u2 = sched.ul_get_usage(TdmaTime { t: 1, f: 2, m: 1, h: 0 });
        let u3 = sched.ul_get_usage(TdmaTime { t: 1, f: 3, m: 1, h: 0 });
        tracing::info!("usage ts 1/2/3: {:?}/{:?}/{:?}", u1, u2, u3);

        assert_eq!(grant2.capacity_allocation, BasicSlotgrantCapAlloc::Grant3Slots);
        assert_eq!(grant2.granting_delay, BasicSlotgrantGrantingDelay::DelayNOpportunities(1));
    }

    /// Reserves one subslot on ts1 for `ssi` and returns the uplink frame it was booked in.
    fn booked_ts1_frame(sched: &mut BsChannelScheduler, ssi: u32) -> u8 {
        let addr = TetraAddress { ssi_type: SsiType::Issi, ssi };
        let (grant, _) = sched.ul_process_cap_req(1, addr, &ReservationRequirement::Req1Subslot).expect("a free subslot");
        assert_eq!(grant.granting_delay, BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity);
        (1..=18u8)
            .find(|&f| {
                let ts = TdmaTime { t: 1, f, m: sched.cur_dltime.m, h: sched.cur_dltime.h };
                sched.ul_get_slot_owner(ts, PhyBlockNum::Block1) == Some(ssi)
            })
            .expect("the subslot is booked")
    }

    /// Field case (BS1 debug log 2026-11-01): a grant enqueued after this tick's downlink slot was
    /// built (LLC sends at the end of the tick in 29/08/4, DL 29/09/1 already built) went out in
    /// DL 29/10/1 but was booked for UL 29/09/1. Granting delay 0 means the uplink slot in the
    /// same frame as the downlink slot that carries the grant (TS 100 392-2 clause 23.5.2.2.2).
    #[test]
    fn test_grant_after_the_dl_slot_is_built_is_booked_in_the_next_frame() {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(TdmaTime { t: 4, f: 8, m: 1, h: 0 });
        // Before the slot is built, DL 9/1 still carries the grant: UL 9/1.
        assert_eq!(booked_ts1_frame(&mut sched, 1001), 9);
        let _ = sched.finalize_ts_for_tick();
        // DL 9/1 is gone; the grant goes out in DL 10/1: UL 10/1.
        assert_eq!(booked_ts1_frame(&mut sched, 1002), 10);
    }

    /// In the tick of ts1 itself, DL ts1 of this frame was built in the tick before.
    #[test]
    fn test_grant_in_the_tick_of_its_own_timeslot_is_booked_in_the_next_frame() {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(TdmaTime { t: 1, f: 9, m: 1, h: 0 });
        assert_eq!(booked_ts1_frame(&mut sched, 1001), 10);
    }

    /// No grant goes out on the downlink of frame 18, so a grant due then goes out in frame 1 for
    /// the slot of frame 1 (granting delay 0).
    #[test]
    fn test_grant_due_in_frame_18_starts_in_frame_1() {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(TdmaTime { t: 4, f: 17, m: 1, h: 0 });
        let addr = TetraAddress { ssi_type: SsiType::Issi, ssi: 1001 };
        let (grant, _) = sched.ul_process_cap_req(1, addr, &ReservationRequirement::Req1Slot).expect("a free slot");
        assert_eq!(grant.granting_delay, BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity);
        let frame1 = TdmaTime { t: 1, f: 1, m: 2, h: 0 };
        assert_eq!(sched.ul_get_slot_owner(frame1, PhyBlockNum::Block1), Some(1001));
    }

    /// The MS counts frame 18 when it counts delay opportunities (clause 23.5.2.2.2). A grant sent
    /// in frame 17 for the slot in frame 1 needs a granting delay of 2 (frames 18 and 1), not 1
    /// (that would be frame 18).
    #[test]
    fn test_grant_past_frame_18_counts_frame_18_as_an_opportunity() {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(TdmaTime { t: 4, f: 16, m: 1, h: 0 });
        let first = TetraAddress { ssi_type: SsiType::Issi, ssi: 1001 };
        let second = TetraAddress { ssi_type: SsiType::Issi, ssi: 1002 };
        let (grant, _) = sched.ul_process_cap_req(1, first, &ReservationRequirement::Req1Slot).expect("frame 17");
        assert_eq!(grant.granting_delay, BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity);
        let (grant, _) = sched.ul_process_cap_req(1, second, &ReservationRequirement::Req1Slot).expect("frame 1");
        assert_eq!(grant.granting_delay, BasicSlotgrantGrantingDelay::DelayNOpportunities(2));
        let frame1 = TdmaTime { t: 1, f: 1, m: 2, h: 0 };
        assert_eq!(sched.ul_get_slot_owner(frame1, PhyBlockNum::Block1), Some(1002));
    }

    #[test]
    fn test_dl_tma_gssi_routes_to_mcch() {
        let mut sched = get_testing_slotter();
        let addr = TetraAddress {
            ssi_type: SsiType::Gssi,
            ssi: 2200699,
        };
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let sdu = BitBuffer::new(0);

        sched.dl_enqueue_tma_for_link(3, pdu, sdu, None);

        assert_eq!(sched.dltx_queues[0].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 0);
    }

    #[test]
    fn test_dl_tma_linkless_issi_routes_to_mcch() {
        let mut sched = get_testing_slotter();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200699,
        };
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let sdu = BitBuffer::new(0);

        sched.dl_enqueue_tma_for_link(0, pdu, sdu, None);

        assert_eq!(sched.dltx_queues[0].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 0);
    }

    #[test]
    fn test_dl_tma_issi_routes_by_link_timeslot() {
        let mut sched = get_testing_slotter();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200699,
        };
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let sdu = BitBuffer::new(0);

        sched.dl_enqueue_tma_for_link(3, pdu, sdu, None);

        assert_eq!(sched.dltx_queues[0].len(), 0);
        assert_eq!(sched.dltx_queues[2].len(), 1);
    }

    #[test]
    fn test_dl_tma_issi_avoids_active_dl_traffic_slot() {
        let mut sched = get_testing_slotter();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200699,
        };
        sched.create_circuit(Direction::Dl, test_circuit(Direction::Dl, 3));
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let sdu = BitBuffer::new(0);

        sched.dl_enqueue_tma_for_link(3, pdu, sdu, None);

        assert_eq!(sched.dltx_queues[0].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 0);
    }

    #[test]
    fn test_stealing_requires_active_dl_traffic_slot() {
        let mut sched = get_testing_slotter();

        assert!(!sched.can_deliver_stealing(2));

        sched.create_circuit(Direction::Ul, test_circuit(Direction::Ul, 2));
        assert!(!sched.can_deliver_stealing(2));

        sched.create_circuit(Direction::Dl, test_circuit(Direction::Dl, 2));
        assert!(sched.can_deliver_stealing(2));
    }

    #[test]
    fn test_non_traffic_stealing_is_discarded() {
        let mut sched = get_testing_slotter();

        sched.dl_enqueue_stealing(2, BitBuffer::new(124), None);
        assert!(sched.has_pending_stealing(2));

        assert!(
            sched
                .dl_build_block_from_signalling_schedule(TdmaTime { t: 2, f: 1, m: 1, h: 0 })
                .is_none()
        );
        assert!(!sched.has_pending_stealing(2));
    }

    #[test]
    fn test_frame_18_keeps_stealing_queued() {
        let mut sched = get_testing_slotter();

        sched.dl_enqueue_stealing(2, BitBuffer::new(124), None);
        assert!(sched.has_pending_stealing(2));

        assert!(
            sched
                .dl_build_block_from_signalling_schedule(TdmaTime { t: 2, f: 18, m: 1, h: 0 })
                .is_none()
        );
        assert!(sched.has_pending_stealing(2));
    }

    #[test]
    fn test_frame_18_defers_signaling_on_same_timeslot_queue() {
        let mut sched = get_testing_slotter();
        let addr_ts2 = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200002,
        };
        let addr_ts3 = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200003,
        };
        let pdu_ts2 = BsChannelScheduler::dl_make_minimal_resource(&addr_ts2, None, false);
        let pdu_ts3 = BsChannelScheduler::dl_make_minimal_resource(&addr_ts3, None, false);

        sched.dl_enqueue_tma_for_link(2, pdu_ts2, BitBuffer::new(0), None);
        sched.dl_enqueue_tma_for_link(3, pdu_ts3, BitBuffer::new(0), None);

        assert_eq!(sched.dltx_queues[0].len(), 0);
        assert_eq!(sched.dltx_queues[1].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 1);

        assert!(
            sched
                .dl_build_block_from_signalling_schedule(TdmaTime { t: 2, f: 18, m: 1, h: 0 })
                .is_none()
        );
        assert!(
            sched
                .dl_build_block_from_signalling_schedule(TdmaTime { t: 3, f: 18, m: 1, h: 0 })
                .is_none()
        );

        assert_eq!(sched.dltx_queues[0].len(), 0);
        assert_eq!(sched.dltx_queues[1].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 1);

        assert!(
            sched
                .dl_build_block_from_signalling_schedule(TdmaTime { t: 1, f: 1, m: 2, h: 0 })
                .is_none()
        );

        assert_eq!(sched.dltx_queues[0].len(), 0);
        assert_eq!(sched.dltx_queues[1].len(), 1);
        assert_eq!(sched.dltx_queues[2].len(), 1);
    }

    #[test]
    fn test_dl_grant_and_ack_integration() {
        let mut sched = get_testing_slotter();
        let ts = TdmaTime::default();
        let addr = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 1234,
        };
        let pdu = BsChannelScheduler::dl_make_minimal_resource(&addr, None, false);
        let sdu = BitBuffer::new(0);
        sched.dl_enqueue_tma(pdu, sdu, None);

        let grant = BasicSlotgrant {
            capacity_allocation: BasicSlotgrantCapAlloc::FirstSubslotGranted,
            granting_delay: BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity,
        };

        sched.dl_enqueue_grant(ts.t, addr, grant, None);
        sched.dl_enqueue_random_access_ack(ts.t, addr);

        sched.dump_ul_schedule(true);
        sched.dump_dl_queue();

        assert!(sched.dltx_queues[ts.t as usize - 1].len() == 3);

        tracing::info!("Integrating queue");
        sched.dl_integrate_sched_elems_for_timeslot(ts);

        sched.dump_ul_schedule(true);
        sched.dump_dl_queue();

        assert!(sched.dltx_queues[ts.t as usize - 1].len() == 1);
    }

    // ---- Packet data channel (PDCH) ----

    const PDCH_MS: TetraAddress = TetraAddress {
        ssi_type: SsiType::Issi,
        ssi: 2200699,
    };

    /// The AACH the scheduler emits for timeslot `ts` of the frame after the given multiframe time.
    fn aach_for_ts(sched: &mut BsChannelScheduler, ts: u8) -> AccessAssign {
        // The scheduler finalizes one slot ahead of the downlink time.
        let prev = if ts == 1 { 4 } else { ts - 1 };
        sched.set_dl_time(TdmaTime { t: prev, f: 2, m: 1, h: 0 });
        let slot = sched.finalize_ts_for_tick();
        assert_eq!(slot.ts.t, ts);
        let mut bbk = slot.bbk.expect("bbk").mac_block;
        AccessAssign::from_bitbuf(&mut bbk).expect("AACH should parse")
    }

    #[test]
    fn test_pdch_slot_is_advertised_as_assigned_control() {
        let mut sched = get_testing_slotter();

        let idle = aach_for_ts(&mut sched, 4);
        assert_eq!(idle.dl_usage, AccessAssignDlUsage::Unallocated);
        assert_eq!(idle.ul_usage, AccessAssignUlUsage::Unallocated);

        sched.pdch_join(4, PDCH_MS.ssi);
        let pdch = aach_for_ts(&mut sched, 4);
        assert_eq!(pdch.dl_usage, AccessAssignDlUsage::AssignedControl, "the MS must see its channel as assigned");
        assert_eq!(pdch.ul_usage, AccessAssignUlUsage::AssignedOnly, "the MS must be able to random-access on it");

        let other = aach_for_ts(&mut sched, 3);
        assert_eq!(other.dl_usage, AccessAssignDlUsage::Unallocated, "only the PDCH slot changes");
    }

    #[test]
    fn test_signalling_follows_an_ms_onto_its_pdch() {
        let mut sched = get_testing_slotter();
        let pdu = || BsChannelScheduler::dl_make_minimal_resource(&PDCH_MS, None, false);

        // Not on a PDCH: linkless signalling goes out on the MCCH.
        sched.dl_enqueue_tma_for_link(0, pdu(), BitBuffer::new(0), None);
        assert_eq!(sched.dltx_queues[0].len(), 1);

        // On the PDCH: the same request, and one naming the MCCH link, both go to TS4.
        sched.pdch_join(4, PDCH_MS.ssi);
        sched.dl_enqueue_tma_for_link(0, pdu(), BitBuffer::new(0), None);
        sched.dl_enqueue_tma_for_link(1, pdu(), BitBuffer::new(0), None);
        assert_eq!(sched.dltx_queues[0].len(), 1, "nothing more on the MCCH");
        assert_eq!(sched.dltx_queues[3].len(), 2);

        // Another MS is unaffected.
        let other = TetraAddress {
            ssi_type: SsiType::Issi,
            ssi: 2200700,
        };
        sched.dl_enqueue_tma_for_link(0, BsChannelScheduler::dl_make_minimal_resource(&other, None, false), BitBuffer::new(0), None);
        assert_eq!(sched.dltx_queues[0].len(), 2);

        // Group signalling stays on the MCCH.
        let group = TetraAddress {
            ssi_type: SsiType::Gssi,
            ssi: PDCH_MS.ssi,
        };
        sched.dl_enqueue_tma_for_link(0, BsChannelScheduler::dl_make_minimal_resource(&group, None, false), BitBuffer::new(0), None);
        assert_eq!(sched.dltx_queues[0].len(), 3);
    }

    #[test]
    fn test_pdch_lapses_when_the_ms_goes_quiet_and_uplink_keeps_it() {
        let mut sched = get_testing_slotter();
        sched.pdch_join(4, PDCH_MS.ssi);

        for _ in 0..PDCH_HOLD_FRAMES - 1 {
            sched.pdch_age_one_frame();
        }
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), Some(4), "still held one frame before the limit");

        // Heard on the PDCH: the hold starts again.
        sched.pdch_note_uplink(TdmaTime { t: 4, f: 5, m: 1, h: 0 }, PDCH_MS.ssi, false);
        for _ in 0..PDCH_HOLD_FRAMES - 1 {
            sched.pdch_age_one_frame();
        }
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), Some(4));

        sched.pdch_age_one_frame();
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), None, "lapsed after a full hold with no uplink");
        assert_eq!(sched.take_pdch_left(), [PDCH_MS.ssi], "SNDCP has to know");
        next_slot(&mut sched, 4);
        assert!(!sched.is_pdch(4));
    }

    #[test]
    fn test_idle_slots_of_the_pdch_can_be_received() {
        let idle = |sched: &mut BsChannelScheduler| {
            // Four multiframes, in which the mandatory BSCH passes every timeslot once
            let mut slots = Vec::new();
            while slots.len() < 4 * 18 {
                sched.tick_start(sched.cur_dltime.add_timeslots(1));
                let slot = sched.finalize_ts_for_tick();
                if slot.ts.t == 4 {
                    assert!(slot.bbk.is_some());
                    slots.push((slot.ts, slot.blk1.unwrap().logical_channel, slot.blk2.map(|b| b.logical_channel)));
                }
            }
            slots
        };
        let mut sched = get_testing_slotter();
        let unallocated = (LogicalChannel::Bsch, Some(LogicalChannel::Bnch));
        assert!(idle(&mut sched).iter().all(|(_, blk1, blk2)| (*blk1, *blk2) == unallocated));

        sched.pdch_join(4, PDCH_MS.ssi);
        let check = |slots: Vec<(TdmaTime, LogicalChannel, Option<LogicalChannel>)>| {
            for (ts, blk1, blk2) in &slots {
                let wanted = match ts.f {
                    18 if (ts.m + ts.t) % 4 == 3 => unallocated,
                    18 => (LogicalChannel::SchHd, Some(LogicalChannel::Bnch)),
                    _ => (LogicalChannel::SchF, None),
                };
                assert_eq!((*blk1, *blk2), wanted, "{ts}");
            }
            let sync = slots.iter().filter(|(_, blk1, _)| *blk1 == LogicalChannel::Bsch).count();
            assert_eq!(sync, 1, "the BSCH of frame 18 stays");
        };
        check(idle(&mut sched));

        // An MS that was given up may not know yet, and has to receive that the channel is gone
        sched.pdch_leave(PDCH_MS.ssi);
        check(idle(&mut sched));
    }

    /// A downlink slot as a radio sees it.
    struct DlSlot {
        ts: TdmaTime,
        /// The MAC-RESOURCE PDUs with their TM-SDUs
        resources: Vec<(MacResource, BitBuffer)>,
        /// The slot ends with a fragment (MAC-FRAG or MAC-END)
        has_fragment: bool,
        aach: Option<AccessAssign>,
    }

    impl DlSlot {
        fn grant_for(&self, ssi: u32) -> Option<&BasicSlotgrant> {
            let mut grants = self.resources.iter().filter(|(pdu, _)| pdu.addr.is_some_and(|a| a.ssi == ssi));
            grants.find_map(|(pdu, _)| pdu.slot_granting_element.as_ref())
        }

        /// The uplink slot is open for random access.
        fn is_open(&self) -> bool {
            self.aach.as_ref().unwrap().f2_af.as_ref().unwrap().base_frame_len != 0
        }
    }

    /// Runs the scheduler, one timeslot after the other, up to the next downlink slot of `t`.
    fn next_slot(sched: &mut BsChannelScheduler, t: u8) -> DlSlot {
        loop {
            sched.tick_start(sched.cur_dltime.add_timeslots(1));
            let slot = sched.finalize_ts_for_tick();
            if slot.ts.t != t {
                continue;
            }
            let mut decoded = DlSlot {
                ts: slot.ts,
                resources: Vec::new(),
                has_fragment: false,
                aach: None,
            };
            if slot.ts.f != 18 {
                decoded.aach = Some(AccessAssign::from_bitbuf(&mut slot.bbk.unwrap().mac_block).unwrap());
            }
            let block = slot.blk1.unwrap();
            if block.logical_channel == LogicalChannel::SchF {
                let mut buf = block.mac_block;
                while buf.get_len_remaining() >= NULL_PDU_LEN_BITS {
                    if buf.peek_bits(2) != Some(0) {
                        decoded.has_fragment = true;
                        break;
                    }
                    let start = buf.get_pos();
                    let pdu = MacResource::from_bitbuf(&mut buf).unwrap();
                    if pdu.is_null_pdu() {
                        break;
                    }
                    let end = if pdu.length_ind == 0b111111 { SCH_F_CAP } else { (start + pdu.length_ind as usize * 8).min(SCH_F_CAP) };
                    let mut sdu = BitBuffer::new_autoexpand(end - buf.get_pos());
                    while buf.get_pos() < end {
                        sdu.write_bits(buf.read_bits(1).unwrap(), 1);
                    }
                    sdu.seek(0);
                    decoded.resources.push((pdu, sdu));
                }
            }
            return decoded;
        }
    }

    /// A scheduler with `ssis` on the packet data channel, which has just built the slot `at` of it.
    fn pdch_with(ssis: &[u32], at: TdmaTime) -> BsChannelScheduler {
        assert_eq!(at.t, 4);
        let mut sched = get_testing_slotter();
        sched.set_dl_time(at.add_timeslots(-5));
        for &ssi in ssis {
            sched.pdch_join(4, ssi);
        }
        assert_eq!(next_slot(&mut sched, 4).ts, at);
        sched
    }

    fn asks(sched: &mut BsChannelScheduler, at: TdmaTime, ssi: u32, requirement: ReservationRequirement, random_access: bool) {
        assert!(sched.pdch_note_capacity(at, TetraAddress::issi(ssi), Some(requirement), false, random_access));
    }

    fn grant(capacity_allocation: BasicSlotgrantCapAlloc, delay: u8) -> BasicSlotgrant {
        BasicSlotgrant {
            capacity_allocation,
            granting_delay: match delay {
                0 => BasicSlotgrantGrantingDelay::CapAllocAtNextOpportunity,
                n => BasicSlotgrantGrantingDelay::DelayNOpportunities(n),
            },
        }
    }

    fn resource(ssi: u32) -> MacResource {
        BsChannelScheduler::dl_make_minimal_resource(&TetraAddress::issi(ssi), None, false)
    }

    /// An AL-DATA or AL-FINAL PDU of the full length.
    fn segment(is_final: bool, ack_requested: bool) -> BitBuffer {
        let mut sdu = BitBuffer::new_autoexpand(213);
        AlData {
            is_final,
            ack_requested,
            ns: 0,
            ss: 0,
        }
        .to_bitbuf(&mut sdu);
        sdu.write_zeroes(213 - AlData::HEADER_LEN);
        sdu.seek(0);
        sdu
    }

    /// A MAC-RESOURCE that sends PDCH_MS to timeslot 4, or back to common control.
    fn allocation(alloc_type: ChanAllocType, ts_assigned: [bool; 4]) -> MacResource {
        let mut pdu = resource(PDCH_MS.ssi);
        pdu.chan_alloc_element = Some(ChanAllocElement {
            alloc_type,
            ts_assigned,
            ul_dl_assigned: UlDlAssignment::Both,
            clch_permission: false,
            cell_change_flag: false,
            carrier_num: 1001,
            ext: None,
            mon_pattern: 1,
            frame18_mon_pattern: None,
        });
        pdu
    }

    const F5: TdmaTime = TdmaTime { t: 4, f: 5, m: 1, h: 0 };

    #[test]
    fn test_ms_heard_on_the_mcch_has_left_its_pdch() {
        let mut sched = get_testing_slotter();
        let mcch = |f| TdmaTime { t: 1, f, m: 1, h: 0 };
        sched.set_dl_time(TdmaTime { t: 1, f: 3, m: 1, h: 0 });
        sched.dl_enqueue_tma_for_link(
            1,
            allocation(ChanAllocType::Replace, [false, false, false, true]),
            BitBuffer::from_bitstr("0001"),
            None,
        );
        sched.pdch_join(4, PDCH_MS.ssi);

        // What it sent before it could have received the allocation only crossed with it
        sched.pdch_note_uplink(mcch(3), PDCH_MS.ssi, true);
        assert_eq!(next_slot(&mut sched, 1).ts, mcch(4));
        sched.pdch_note_uplink(mcch(3), PDCH_MS.ssi, true);
        sched.pdch_note_uplink(mcch(4), PDCH_MS.ssi, true);
        // The answer to the allocation in a subslot granted there is no sign either
        sched.pdch_note_uplink(mcch(5), PDCH_MS.ssi, false);
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), Some(4));
        assert!(sched.take_pdch_left().is_empty());

        // The allocation is out, and the MS still asks on the MCCH: it did not get it, or went back
        sched.pdch_note_uplink(mcch(5), PDCH_MS.ssi, true);
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), None);
        assert_eq!(sched.take_pdch_left(), [PDCH_MS.ssi]);
        sched.pdch_note_uplink(mcch(6), PDCH_MS.ssi, true);
        assert!(sched.take_pdch_left().is_empty(), "reported once");
        next_slot(&mut sched, 4);
        assert!(!sched.is_pdch(4), "nobody is left on the channel");
    }

    #[test]
    fn test_a_repeated_allocation_does_not_hide_that_the_ms_is_gone() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        let to_ts4 = || allocation(ChanAllocType::Replace, [false, false, false, true]);
        sched.dl_enqueue_tma_for_link(1, to_ts4(), BitBuffer::from_bitstr("0001"), None);
        assert_eq!(next_slot(&mut sched, 4).resources.len(), 1);
        // Repeated by the LLC, and still on its way
        sched.dl_enqueue_tma_for_link(1, to_ts4(), BitBuffer::from_bitstr("0001"), None);
        sched.pdch_join(4, PDCH_MS.ssi);
        sched.pdch_note_uplink(TdmaTime { t: 1, f: 8, m: 1, h: 0 }, PDCH_MS.ssi, true);
        assert_eq!(sched.take_pdch_left(), [PDCH_MS.ssi]);
    }

    #[test]
    fn test_a_released_ms_still_finds_its_channel_assigned() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.dl_enqueue_tma_for_link(0, allocation(ChanAllocType::QuitAndGo, [false; 4]), BitBuffer::from_bitstr("0001"), None);
        sched.pdch_leave(PDCH_MS.ssi);

        // Everything new goes out on the MCCH again, the release itself on the channel
        assert_eq!(sched.pdch_of(PDCH_MS.ssi), None);
        sched.dl_enqueue_tma_for_link(0, resource(PDCH_MS.ssi), BitBuffer::new(0), None);
        assert_eq!(sched.dltx_queues[0].len(), 1);
        let release = next_slot(&mut sched, 4);
        assert_eq!(release.resources.len(), 1);
        assert_eq!(release.aach.unwrap().dl_usage, AccessAssignDlUsage::AssignedControl, "or the MS would not read it");
        assert_eq!(next_slot(&mut sched, 4).aach.unwrap().dl_usage, AccessAssignDlUsage::Unallocated);
        assert!(sched.take_pdch_left().is_empty(), "SNDCP sent it away and knows");
    }

    #[test]
    fn test_a_released_ms_that_has_not_heard_it_is_on_its_channel_again() {
        let (a, b) = (PDCH_MS.ssi, 2200700);
        for shared in [true, false] {
            let radios: &[u32] = if shared { &[a, b] } else { &[a] };
            let mut sched = pdch_with(radios, F5);
            sched.dl_enqueue_tma_for_link(0, allocation(ChanAllocType::QuitAndGo, [false; 4]), BitBuffer::from_bitstr("0001"), None);
            sched.pdch_leave(a);
            next_slot(&mut sched, 4);
            next_slot(&mut sched, 4);
            assert_eq!(sched.is_pdch(4), shared);

            // As long as another MS keeps the channel assigned, it can go on asking there
            let at = sched.cur_dltime.add_timeslots(1);
            sched.pdch_note_uplink(at, a, true);
            asks(&mut sched, at, a, ReservationRequirement::Req2Slots, true);
            assert_eq!(sched.pdch_of(a), shared.then_some(4));
            assert_eq!(next_slot(&mut sched, 4).grant_for(a).is_some(), shared);
        }
    }

    #[test]
    fn test_a_released_ms_gets_no_more_slots_for_what_it_sent_before_it_left() {
        let (a, b) = (PDCH_MS.ssi, 2200700);
        let mut sched = pdch_with(&[a, b], F5);
        sched.pdch_leave(a);
        next_slot(&mut sched, 4);

        // Reserved access: a slot it was granted earlier
        let at = sched.cur_dltime.add_timeslots(1);
        sched.pdch_note_uplink(at, a, false);
        asks(&mut sched, at, a, ReservationRequirement::Req2Slots, false);
        assert!(next_slot(&mut sched, 4).grant_for(a).is_none());
    }

    #[test]
    fn test_a_released_ms_is_forgotten_after_a_while() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.pdch_leave(PDCH_MS.ssi);
        next_slot(&mut sched, 4); // one frame later
        for _ in 1..PDCH_MEMORY_FRAMES {
            assert_eq!(sched.pdch_ms.len(), 1);
            sched.pdch_age_one_frame();
        }
        assert!(sched.pdch_ms.is_empty());
        assert!(sched.take_pdch_left().is_empty(), "SNDCP sent it away itself");
    }

    const TS3_AND_TS4: [bool; 4] = [false, false, true, true];

    /// The same with PDCH_MS alone, on TS3 and TS4
    fn wide_pdch(turnaround: Turnaround) -> BsChannelScheduler {
        let mut sched = get_testing_slotter();
        sched.set_dl_time(F5.add_timeslots(-5));
        sched.pdch_join_slots(TS3_AND_TS4, PDCH_MS.ssi, turnaround);
        assert_eq!(next_slot(&mut sched, 4).ts, F5);
        sched
    }

    fn queue_segments(sched: &mut BsChannelScheduler, count: usize) {
        for _ in 0..count {
            sched.dl_enqueue_tma(resource(PDCH_MS.ssi), segment(false, false), None);
        }
    }

    fn start_call(sched: &mut BsChannelScheduler, ts: u8) {
        sched.create_circuit(
            Direction::Both,
            Circuit {
                direction: Direction::Both,
                carrier_num: sched.carrier_num,
                ts,
                peer_carrier_num: None,
                peer_ts: None,
                usage: 5,
                circuit_mode: tetra_saps::control::enums::circuit_mode_type::CircuitModeType::TchS,
                speech_service: Some(0),
                etee_encrypted: false,
                dl_media_source: CircuitDlMediaSource::SwMI,
            },
        );
    }

    #[test]
    fn test_wide_pdch_sends_segments_on_all_its_timeslots() {
        let mut sched = wide_pdch(Turnaround::Slow);
        queue_segments(&mut sched, 5);
        for (t, segments) in [(3, 1), (4, 1), (3, 1), (4, 1), (3, 1), (4, 0)] {
            let slot = next_slot(&mut sched, t);
            assert_eq!(slot.resources.len(), segments, "at {}", slot.ts);
            // Both are marked as its channel
            assert_eq!(slot.aach.unwrap().dl_usage, AccessAssignDlUsage::AssignedControl);
        }
        assert!(sched.dltx_queues.iter().all(Vec::is_empty));

        // Everything else stays on the highest timeslot
        sched.dl_enqueue_tma(resource(PDCH_MS.ssi), BitBuffer::from_bitstr("0011000011110000"), None);
        assert!(next_slot(&mut sched, 3).resources.is_empty());
        assert_eq!(next_slot(&mut sched, 4).resources.len(), 1);
    }

    #[test]
    fn test_wide_pdch_counts_a_grant_over_all_its_timeslots() {
        let ms = PDCH_MS.ssi;
        let mut sched = wide_pdch(Turnaround::Duplex);
        asks(&mut sched, F5, ms, ReservationRequirement::Req3Slots, true);
        // Clause 23.3.5: the next slot of the channel is the one on TS3
        let slot = next_slot(&mut sched, 3);
        assert_eq!(slot.ts, F5.add_timeslots(3));
        assert_eq!(slot.grant_for(ms), Some(&grant(BasicSlotgrantCapAlloc::Grant3Slots, 0)));
        for (offset, owner) in [(3, Some(ms)), (4, Some(ms)), (7, Some(ms)), (8, None)] {
            assert_eq!(sched.ul_get_slot_owner(F5.add_timeslots(offset), PhyBlockNum::Both), owner, "{offset}");
        }
    }

    /// An uplink slot is on air two slots after the downlink slot with its number, so the MS that
    /// sends in TS3 of one frame cannot receive TS4 of the same frame.
    #[test]
    fn test_nothing_goes_to_an_ms_while_it_sends() {
        for (turnaround, heard) in [
            (Turnaround::Slow, [1, 0, 1, 1]),
            (Turnaround::Fast, [1, 1, 1, 1]),
            (Turnaround::Duplex, [1, 1, 1, 1]),
        ] {
            let ms = PDCH_MS.ssi;
            let mut sched = wide_pdch(turnaround);
            asks(&mut sched, F5, ms, ReservationRequirement::Req1Slot, true);
            queue_segments(&mut sched, 6);
            let mut slots = Vec::new();
            for t in [3, 4, 3, 4] {
                let slot = next_slot(&mut sched, t);
                slots.push(slot.resources.iter().filter(|(_, sdu)| sdu.get_len() > 100).count());
                if slots.len() == 1 {
                    assert!(slot.grant_for(ms).is_some());
                }
            }
            // The first slot has room for the grant or for a segment
            slots[0] = 1;
            assert_eq!(slots, heard, "{turnaround:?}");
        }
    }

    #[test]
    fn test_call_takes_a_timeslot_of_a_wide_pdch() {
        let ms = PDCH_MS.ssi;
        let mut sched = wide_pdch(Turnaround::Slow);
        asks(&mut sched, F5, ms, ReservationRequirement::Req2Slots, true);
        assert!(next_slot(&mut sched, 3).grant_for(ms).is_some());

        start_call(&mut sched, 3);
        assert_eq!(sched.take_pdch_narrowed(), [(ms, [false, false, false, true])]);
        assert!(!sched.is_pdch(3) && sched.is_pdch(4) && sched.pdch_of(ms) == Some(4));
        assert_eq!(sched.pdch_widths().count(), 0);
        sched.pdch_enqueue_first(ms, allocation(ChanAllocType::Replace, [false, false, false, true]));
        // Until it has heard of that, no more grants, and it is not told while it sends
        asks(&mut sched, F5.add_timeslots(4), ms, ReservationRequirement::Req1Slot, false);
        assert!(next_slot(&mut sched, 4).resources.is_empty());
        let slot = loop {
            let slot = next_slot(&mut sched, 4);
            if !slot.resources.is_empty() {
                break slot;
            }
            assert!(slot.ts.diff(F5) <= 12, "at the latest when it has used its grant");
        };
        assert!(slot.resources[0].0.chan_alloc_element.is_some());
        assert_eq!(slot.grant_for(ms), None);
        // From then on the channel has one timeslot
        assert!(next_slot(&mut sched, 4).grant_for(ms).is_some());
    }

    /// An allocation for a call that comes before it has gone out does not name the call's timeslot.
    #[test]
    fn test_call_takes_a_timeslot_from_an_allocation_in_the_queue() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.dl_enqueue_tma(allocation(ChanAllocType::Replace, TS3_AND_TS4), BitBuffer::new(0), None);
        sched.pdch_join_slots(TS3_AND_TS4, PDCH_MS.ssi, Turnaround::Slow);
        assert!(sched.is_pdch(3), "nobody else gets the timeslot");
        assert_eq!(sched.pdch_widths().count(), 0, "the MS does not know of it yet");
        start_call(&mut sched, 3);
        assert_eq!(sched.take_pdch_narrowed(), []);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources[0].0.chan_alloc_element.as_ref().unwrap().ts_assigned, [false, false, false, true]);
        assert_eq!(sched.pdch_widths().count(), 0);
    }

    #[test]
    fn test_pdch_gets_wider_when_the_allocation_has_gone_out() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.dl_enqueue_tma(allocation(ChanAllocType::Replace, TS3_AND_TS4), BitBuffer::new(0), None);
        sched.pdch_join_slots(TS3_AND_TS4, PDCH_MS.ssi, Turnaround::Slow);
        queue_segments(&mut sched, 3);
        assert!(next_slot(&mut sched, 3).resources.is_empty());
        assert!(next_slot(&mut sched, 4).resources[0].0.chan_alloc_element.is_some());
        assert_eq!(sched.pdch_widths().collect::<Vec<_>>(), [(PDCH_MS.ssi, 2)]);
        assert_eq!(next_slot(&mut sched, 3).resources.len(), 1);
    }

    /// An MS that has not noticed yet that a call has taken its channel asks for capacity there. It gets
    /// none: the slots belong to the call.
    #[test]
    fn test_ms_driven_from_its_pdch_gets_no_grant_in_the_call() {
        let ms = PDCH_MS.ssi;
        let mut sched = pdch_with(&[ms], F5);
        start_call(&mut sched, 4);
        assert_eq!(sched.pdch_of(ms), None);
        asks(&mut sched, F5.add_timeslots(8), ms, ReservationRequirement::Req2Slots, true);
        assert!(!sched.pdch_note_capacity(F5.add_timeslots(40), PDCH_MS, Some(ReservationRequirement::Req2Slots), false, true));
    }

    #[test]
    fn test_pdch_grant_covers_the_need_and_marks_its_slots() {
        let ms = PDCH_MS.ssi;
        let mut sched = pdch_with(&[ms], F5);
        asks(&mut sched, F5, ms, ReservationRequirement::Req4Slots, true);
        sched.dl_enqueue_random_access_ack(4, PDCH_MS);

        // The grant goes out in the next slot, counts from there and acknowledges the access
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.ts, F5.add_timeslots(4));
        assert_eq!(slot.resources.len(), 1);
        let (pdu, _) = &slot.resources[0];
        assert_eq!(pdu.slot_granting_element, Some(grant(BasicSlotgrantCapAlloc::Grant4Slots, 0)));
        assert!(pdu.random_access_flag);
        assert_eq!(pdu.usage_marker, None, "ignored without a channel allocation (clause 23.5.5)");
        assert!(!slot.is_open());

        // The MS states its whole need in each segment. The slots it has are part of that.
        for left in [ReservationRequirement::Req3Slots, ReservationRequirement::Req2Slots, ReservationRequirement::Req1Slot] {
            let at = sched.cur_dltime.add_timeslots(1);
            asks(&mut sched, at, ms, left, false);
            let slot = next_slot(&mut sched, 4);
            assert_eq!(slot.grant_for(ms), None, "{left:?} are granted already");
            assert!(!slot.is_open());
        }
        assert!(next_slot(&mut sched, 4).is_open());
    }

    #[test]
    fn test_pdch_grant_adds_what_is_missing() {
        let ms = PDCH_MS.ssi;
        let mut sched = pdch_with(&[ms], F5);
        asks(&mut sched, F5, ms, ReservationRequirement::Req17Slots, true);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(ms), Some(&grant(BasicSlotgrantCapAlloc::Grant8Slots, 0)), "not all at once");

        // One slot before the end it gets more, right behind the slots it has
        for used in 1..=7 {
            let at = sched.cur_dltime.add_timeslots(1);
            asks(&mut sched, at, ms, ReservationRequirement::Req10Slots, false);
            let slot = next_slot(&mut sched, 4);
            match used {
                // Up to frame 18, which is never granted
                7 => assert_eq!(slot.grant_for(ms), Some(&grant(BasicSlotgrantCapAlloc::Grant4Slots, 1))),
                _ => assert_eq!(slot.grant_for(ms), None),
            }
        }
        assert_eq!(sched.cur_dltime.f, 13);
        assert_eq!(sched.ul_get_slot_owner(TdmaTime { t: 4, f: 17, m: 1, h: 0 }, PhyBlockNum::Both), Some(ms));
        assert_eq!(sched.ul_get_slot_owner(TdmaTime { t: 4, f: 18, m: 1, h: 0 }, PhyBlockNum::Both), None);
    }

    #[test]
    fn test_pdch_slots_the_ms_will_not_use_are_free_again() {
        let ms = PDCH_MS.ssi;
        let mut sched = pdch_with(&[ms], F5);
        asks(&mut sched, F5, ms, ReservationRequirement::Req6Slots, true);
        assert!(!next_slot(&mut sched, 4).is_open());
        assert!(!next_slot(&mut sched, 4).is_open());

        // A block without a reservation requirement gives the rest back (clause 23.5.2.3.1)
        let at = sched.cur_dltime.add_timeslots(1);
        assert!(sched.pdch_note_capacity(at, PDCH_MS, None, false, false));
        assert!(next_slot(&mut sched, 4).is_open());

        // An MS that asks by random access does not know of any slots
        let at = sched.cur_dltime.add_timeslots(1);
        asks(&mut sched, at, ms, ReservationRequirement::Req2Slots, true);
        assert!(next_slot(&mut sched, 4).grant_for(ms).is_some());
        let at = sched.cur_dltime.add_timeslots(1);
        asks(&mut sched, at, ms, ReservationRequirement::Req3Slots, true);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(ms), Some(&grant(BasicSlotgrantCapAlloc::Grant3Slots, 0)));
    }

    #[test]
    fn test_an_ms_that_waits_for_slots_keeps_what_it_gets_meanwhile() {
        let (a, b) = (PDCH_MS.ssi, 2200700);
        let mut sched = pdch_with(&[a, b], F5);
        asks(&mut sched, F5, a, ReservationRequirement::Req3Slots, true);
        next_slot(&mut sched, 4);

        // B asks for more slots in a row than there are, and has to answer a segment
        let at = sched.cur_dltime.add_timeslots(1);
        assert!(sched.pdch_note_capacity(at, TetraAddress::issi(b), Some(ReservationRequirement::Req17Slots), true, true));
        sched.dl_enqueue_tma_for_link(4, resource(b), segment(true, true), None);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(b), Some(&grant(BasicSlotgrantCapAlloc::FirstSubslotGranted, 2)), "behind the slots of A");

        next_slot(&mut sched, 4);
        assert_eq!(sched.ul_get_slot_owner(slot.ts.add_timeslots(8), PhyBlockNum::Block1), Some(b));
    }

    #[test]
    fn test_a_fragmented_message_gets_all_its_slots_at_once() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], TdmaTime { t: 4, f: 14, m: 1, h: 0 });
        let at = sched.cur_dltime.add_timeslots(1);
        assert!(sched.pdch_note_capacity(at, PDCH_MS, Some(ReservationRequirement::Req4Slots), true, true));
        // Frames 15 to 17 are too few, and its fragments cannot ask for the rest
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(PDCH_MS.ssi), Some(&grant(BasicSlotgrantCapAlloc::Grant4Slots, 4)));
        assert_eq!(sched.ul_get_slot_owner(TdmaTime { t: 4, f: 1, m: 2, h: 0 }, PhyBlockNum::Both), Some(PDCH_MS.ssi));
    }

    #[test]
    fn test_two_ms_share_a_pdch() {
        let (a, b) = (PDCH_MS.ssi, 2200700);
        let mut sched = pdch_with(&[a, b], TdmaTime { t: 4, f: 2, m: 1, h: 0 });
        let at = sched.cur_dltime.add_timeslots(1);
        asks(&mut sched, at, a, ReservationRequirement::Req10Slots, true);
        asks(&mut sched, at, b, ReservationRequirement::Req3Slots, true);

        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(a), Some(&grant(BasicSlotgrantCapAlloc::Grant8Slots, 0)));
        // One slot in between stays open for random access
        assert_eq!(slot.grant_for(b), Some(&grant(BasicSlotgrantCapAlloc::Grant3Slots, 9)));
        let open: Vec<bool> = (0..12).map(|_| next_slot(&mut sched, 4).is_open()).collect();
        assert_eq!(open, [false, false, false, false, false, false, false, true, false, false, false, true]);
    }

    #[test]
    fn test_a_grant_counts_from_the_slot_it_goes_out_in() {
        let (a, b) = (PDCH_MS.ssi, 2200700);
        let mut sched = pdch_with(&[a, b], F5);
        // A segment for each of them, and both ask: only one segment fits, but both grants do
        sched.dl_enqueue_tma_for_link(4, resource(a), segment(false, false), None);
        sched.dl_enqueue_tma_for_link(4, resource(b), segment(false, false), None);
        asks(&mut sched, F5, a, ReservationRequirement::Req1Slot, false);
        asks(&mut sched, F5, b, ReservationRequirement::Req1Slot, false);

        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources.len(), 1, "the segment for A with its grant fills the slot");
        assert_eq!(slot.grant_for(a), Some(&grant(BasicSlotgrantCapAlloc::Grant1Slot, 0)));
        assert_eq!(slot.resources[0].1.get_len(), 213);
        // B gets its own one frame later, and it is right for that slot
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources.len(), 1);
        assert_eq!(slot.grant_for(b), Some(&grant(BasicSlotgrantCapAlloc::Grant1Slot, 1)));
        assert_eq!(sched.ul_get_slot_owner(slot.ts.add_timeslots(4), PhyBlockNum::Both), Some(b));
    }

    #[test]
    fn test_a_segment_is_never_fragmented() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.dl_enqueue_tma_for_link(4, resource(PDCH_MS.ssi), BitBuffer::from_bitstr("00110000"), None);
        sched.dl_enqueue_tma_for_link(4, resource(PDCH_MS.ssi), segment(true, false), None);

        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources.len(), 1, "the segment waits for a slot of its own");
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources.len(), 1);
        assert_ne!(slot.resources[0].0.length_ind, 0b111111);
        assert_eq!(slot.resources[0].1.get_len(), 213);
    }

    #[test]
    fn test_a_grant_goes_out_ahead_of_a_long_message() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.dl_enqueue_tma_for_link(4, resource(PDCH_MS.ssi), pattern_sdu(700), None);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.resources[0].0.length_ind, 0b111111, "the first fragment");

        asks(&mut sched, slot.ts, PDCH_MS.ssi, ReservationRequirement::Req2Slots, false);
        let slot = next_slot(&mut sched, 4);
        assert_eq!(slot.grant_for(PDCH_MS.ssi), Some(&grant(BasicSlotgrantCapAlloc::Grant2Slots, 0)));
        assert!(slot.has_fragment, "the message goes on behind it");
    }

    #[test]
    fn test_a_subslot_for_the_answer_goes_out_with_the_question() {
        let ms = PDCH_MS.ssi;
        let first = Some(grant(BasicSlotgrantCapAlloc::FirstSubslotGranted, 0));
        for (sdu, expected) in [
            (segment(true, true), first.clone()),
            (segment(false, true), first.clone()),
            (segment(true, false), None),
            // BL-ADATA, BL-DATA, BL-UDATA, BL-ACK and the ones with a check sequence
            (BitBuffer::from_bitstr("00000010"), first.clone()),
            (BitBuffer::from_bitstr("00010010"), first.clone()),
            (BitBuffer::from_bitstr("00100010"), None),
            (BitBuffer::from_bitstr("00110010"), None),
            (BitBuffer::from_bitstr("01000010"), first.clone()),
            (BitBuffer::from_bitstr("01010010"), first.clone()),
            // AL-DISC "close" and its answer "success"
            (BitBuffer::from_bitstr("1111100001"), first.clone()),
            (BitBuffer::from_bitstr("1111100000"), None),
        ] {
            let mut sched = pdch_with(&[ms], F5);
            let text = sdu.dump_bin();
            sched.dl_enqueue_tma_for_link(4, resource(ms), sdu, None);
            let slot = next_slot(&mut sched, 4);
            assert_eq!(slot.resources.len(), 1, "{text}");
            assert_eq!(slot.resources[0].0.slot_granting_element, expected, "{text}");
            assert_eq!(slot.is_open(), expected.is_none(), "{text}");
        }

        // An MS with slots of its own answers there
        let mut sched = pdch_with(&[ms], F5);
        asks(&mut sched, F5, ms, ReservationRequirement::Req3Slots, true);
        next_slot(&mut sched, 4);
        sched.dl_enqueue_tma_for_link(4, resource(ms), segment(true, true), None);
        assert_eq!(next_slot(&mut sched, 4).grant_for(ms), None);

        // On the MCCH nothing changes
        let mut sched = get_testing_slotter();
        sched.dl_enqueue_tma_for_link(1, resource(ms), BitBuffer::from_bitstr("00010010"), None);
        assert_eq!(next_slot(&mut sched, 1).grant_for(ms), None);
    }

    #[test]
    fn test_voice_takes_the_slot_from_packet_data() {
        let mut sched = get_testing_slotter();
        assert!(sched.pdch_available(4));
        assert!(!sched.pdch_available(1), "the MCCH is never a PDCH");

        sched.pdch_join(4, PDCH_MS.ssi);
        let receipt = TxReporter::new();
        sched.dl_enqueue_tma_for_link(4, resource(PDCH_MS.ssi), segment(true, true), Some(receipt.clone()));
        sched.create_circuit(Direction::Dl, test_circuit(Direction::Dl, 4));

        assert_eq!(sched.pdch_of(PDCH_MS.ssi), None, "the call pre-empts the PDCH");
        assert_eq!(sched.take_pdch_left(), [PDCH_MS.ssi]);
        assert!(receipt.is_discarded(), "nothing is left waiting on the slot");
        assert!(!sched.pdch_available(4), "and no MS is sent there while the call lasts");
        let aach = aach_for_ts(&mut sched, 4);
        assert_eq!(aach.dl_usage, AccessAssignDlUsage::Traffic(4));
    }

    #[test]
    fn test_in_a_call_an_ms_that_was_on_the_pdch_is_like_any_other() {
        let mut sched = pdch_with(&[PDCH_MS.ssi], F5);
        sched.pdch_leave(PDCH_MS.ssi);
        next_slot(&mut sched, 4);
        next_slot(&mut sched, 4);
        assert!(!sched.is_pdch(4));

        sched.create_circuit(Direction::Dl, test_circuit(Direction::Dl, 4));
        let at = sched.cur_dltime.add_timeslots(1);
        let for_packet_data = sched.pdch_note_capacity(at, PDCH_MS, Some(ReservationRequirement::Req1Subslot), false, true);
        assert!(!for_packet_data, "what it asks for in the call is answered as usual");
    }

    /// A cell without air interface encryption keeps the SYSINFO rotation by timeslot it had up to
    /// v0.5.13 (on the MCCH, timeslot 1, only the default definition for access code A); with AIE
    /// the extended services (security element) alternate by frame on every timeslot.
    #[test]
    fn sysinfo_rotation_keeps_the_mcch_unchanged_without_aie() {
        for f in 1..=18u8 {
            let mcch = TdmaTime { t: 1, f, m: 5, h: 0 };
            assert!(!sysinfo_with_ext_services(mcch, false), "clear cell, frame {f}: default definition only");
            assert_eq!(sysinfo_with_ext_services(mcch, true), f % 2 == 0, "AIE cell, frame {f}");
            assert!(sysinfo_with_ext_services(TdmaTime { t: 2, f, m: 5, h: 0 }, false), "timeslot 2 as before");
        }
    }
}
