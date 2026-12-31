use std::collections::HashMap;
use std::time::{Duration, Instant};

use tetra_config::bluestation::SharedConfig;
use tetra_core::freqs::FreqInfo;
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, Direction, PhyBlockNum, Sap, SsiType, TdmaTime, TetraAddress, Todo, unimplemented_log};
use tetra_pdus::llc::enums::llc_pdu_type::LlcPduType;
use tetra_pdus::mle::fields::bs_service_details::BsServiceDetails;
use tetra_pdus::mle::pdus::d_mle_sync::DMleSync;
use tetra_pdus::mle::pdus::d_mle_sysinfo::DMleSysinfo;
use tetra_pdus::umac::enums::mac_pdu_type::MacPduType;
use tetra_pdus::umac::enums::reservation_requirement::ReservationRequirement;
use tetra_pdus::umac::enums::sysinfo_opt_field_flag::SysinfoOptFieldFlag;
use tetra_pdus::umac::fields::channel_allocation::ChanAllocElement;
use tetra_pdus::umac::fields::sysinfo_default_def_for_access_code_a::SysinfoDefaultDefForAccessCodeA;
use tetra_pdus::umac::pdus::mac_access::MacAccess;
use tetra_pdus::umac::pdus::mac_data::MacData;
use tetra_pdus::umac::pdus::mac_end_hu::MacEndHu;
use tetra_pdus::umac::pdus::mac_end_ul::MacEndUl;
use tetra_pdus::umac::pdus::mac_frag_ul::MacFragUl;
use tetra_pdus::umac::pdus::mac_resource::MacResource;
use tetra_pdus::umac::pdus::mac_sync::MacSync;
use tetra_pdus::umac::pdus::mac_sysinfo::MacSysinfo;
use tetra_pdus::umac::pdus::mac_u_blck::MacUBlck;
use tetra_pdus::umac::pdus::mac_u_signal::MacUSignal;
use tetra_saps::control::call_control::{CallControl, Circuit, CircuitDlMediaSource};
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::lcmc::enums::ul_dl_assignment::UlDlAssignment;
use tetra_saps::lcmc::fields::chan_alloc_req::CmceChanAllocReq;
use tetra_saps::tma::{TmaReport, TmaReportInd, TmaUnitdataInd, TmaUnitdataReq};
use tetra_saps::tmv::enums::logical_chans::LogicalChannel;
use tetra_saps::tmv::{TmvConfigureReq, TmvUnitdataReqSlots};
use tetra_saps::{SapMsg, SapMsgInner};

use crate::lmac::components::scrambler;
use crate::net_telemetry::{TelemetryEvent, channel::TelemetrySink, events::McchSlotInfo};
use crate::umac::subcomp::bs_frag::BsFragger;
use crate::umac::subcomp::bs_sched::{BsChannelScheduler, CarrierDownlinkMode, PrecomputedUmacPdus, TCH_S_CAP, Turnaround};
use crate::umac::subcomp::fillbits;
use crate::{MessagePrio, MessageQueue, TetraEntityTrait};

use super::subcomp::bs_defrag::BsDefrag;

pub struct UmacBs {
    self_component: TetraEntity,
    config: SharedConfig,
    dltime: TdmaTime,
    system_wide_services: bool,

    /// This MAC's endpoint ID, for addressing by the higher layers
    /// When using only a single base radio, we can set this to a fixed value
    endpoint_id: u32,

    /// Subcomponents
    /// Uplink reassembly contexts. Public access is used only by testing code
    pub defrag: BsDefrag,
    /// Pending STCH MAC-DATA spanning block1+block2 (length_ind=0b111110), keyed by timeslot.
    pending_stch: Option<PendingStch>,
    // event_label_store: EventLabelStore,
    /// Contains UL/DL scheduling logic
    /// Access to this field is used only by testing code
    pub channel_scheduler: BsChannelScheduler,
    secondary_channel_schedulers: Vec<BsChannelScheduler>,
    /// Timestamp of last received UL voice frame per carrier/timeslot.
    /// Used to detect UL inactivity when a radio disappears mid-transmission.
    last_ul_voice: HashMap<(u16, u8), TdmaTime>,
    /// Level of the radio talking on a traffic timeslot, summed up to the next report:
    /// (ISSI, sum in dBFS, frames). See `note_talker_rssi`.
    talker_rssi: HashMap<(u16, u8), (u32, f64, u32)>,
    /// After FloorReleased (e.g. network hard-preempt), report UL presence to CMCE until
    /// RemoteFloorGranted / FloorGranted / CallEnded clears the watch.
    hangtime_ul_watch: HashMap<(u16, u8), HangtimeUlWatch>,
    /// Local floor owner per traffic carrier/timeslot, used to attribute MAC-U-SIGNAL
    /// uplink signalling that does not carry an address field.
    ul_signal_owner: HashMap<(u16, u8), u32>,
    /// Traffic-slot circuit closes are delayed until queued FACCH/STCH signalling
    /// has had a scheduler turn to leave the BS.
    pending_circuit_closes: HashMap<(u16, u8), PendingCircuitClose>,
    telemetry: Option<TelemetrySink>,
    control_snapshots_enabled: bool,
    control_snapshot_generation: u64,
    control_snapshot_last_emit: Option<Instant>,
    /// Air interface encryption (class 2), shared with the schedulers; `None` = clear cell.
    cipher: Option<std::sync::Arc<crate::aie::cipher::CellCipher>>,
    /// A planned security change (`StackState::air_change`): its downlink slot and the cipher from
    /// then on. The schedulers switch on that slot; the uplink two slots later.
    next_air: Option<(TdmaTime, Option<std::sync::Arc<crate::aie::cipher::CellCipher>>)>,
    /// Radios already reported to telemetry as encrypting (first encrypted uplink PDU seen).
    encrypting_reported: std::collections::HashSet<u32>,
    /// Config generation the cached broadcast PDUs and cipher were built from.
    config_generation: u64,
}

/// Watch UL while hangtime is held so CMCE can defer network talk-permit.
#[derive(Clone, Copy, Debug)]
struct HangtimeUlWatch {
    since: TdmaTime,
    seen_ul: bool,
    last_reported_active: Option<bool>,
}

/// Slots without UL voice after seen voice before declaring quiet (~400 ms).
const HANGTIME_UL_QUIET_TS: i32 = 28;

/// Speech frames averaged into one level report of the talking radio: 17 of the 18 frames of a
/// multiframe carry speech, so this is one report a second (1.02 s).
const TALKER_RSSI_FRAMES: u32 = 17;

#[derive(Clone, Copy, Debug, Default)]
struct PendingCircuitClose {
    dl: bool,
    ul: bool,
    /// Timeslots this close has waited for signalling queued on the channel to go out.
    waited: u8,
}

/// Longest a deferred circuit close waits for signalling queued on the channel: four TDMA frames.
const CIRCUIT_CLOSE_MAX_WAIT_TIMESLOTS: u8 = 16;

struct PendingStch {
    addr: TetraAddress,
    scrambling_code: u32,
    encrypted: bool,
    fill_bits: bool,
    sdu_part: BitBuffer,
}

impl UmacBs {
    pub fn new(config: SharedConfig, telemetry: Option<TelemetrySink>) -> Self {
        let config_generation = config.config_generation();
        let c = config.config();
        let control_snapshots_enabled = c.telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
        let scrambling_code = scrambler::tetra_scramb_get_init(c.net.mcc, c.net.mnc, c.cell.colour_code);
        let system_wide_services = Self::get_system_wide_services_state(&config);
        let precomps = Self::generate_precomps(&config);
        // Air interface encryption (class 2): one cipher context for every carrier of the cell.
        let cipher = crate::aie::effective(&c).map(|aie| {
            let carriers: Vec<u16> = [Some(c.cell.main_carrier), c.cell.secondary_carrier].into_iter().flatten().collect();
            std::sync::Arc::new(crate::aie::cipher::CellCipher::new(aie, &carriers, c.cell.location_area, c.cell.colour_code).with_config(config.clone()))
        });
        let mut secondary_channel_schedulers = Vec::new();
        if let Some(secondary_carrier) = c.cell.secondary_carrier {
            let mut sched = BsChannelScheduler::new(scrambling_code, precomps.clone());
            sched.set_carrier_num(secondary_carrier);
            sched.set_downlink_mode(CarrierDownlinkMode::SecondaryBcchNoMcch);
            sched.set_cipher(cipher.clone());
            secondary_channel_schedulers.push(sched);
        }
        let mut channel_scheduler = BsChannelScheduler::new(scrambling_code, precomps);
        channel_scheduler.set_cipher(cipher.clone());
        Self {
            self_component: TetraEntity::Umac,
            config,
            dltime: TdmaTime::default(),
            system_wide_services,
            endpoint_id: 1,
            defrag: BsDefrag::new(),
            pending_stch: None,
            // event_label_store: EventLabelStore::new(),
            channel_scheduler,
            secondary_channel_schedulers,
            cipher,
            next_air: None,
            last_ul_voice: HashMap::new(),
            talker_rssi: HashMap::new(),
            hangtime_ul_watch: HashMap::new(),
            ul_signal_owner: HashMap::new(),
            pending_circuit_closes: HashMap::new(),
            telemetry,
            control_snapshots_enabled,
            control_snapshot_generation: 0,
            control_snapshot_last_emit: None,
            encrypting_reported: std::collections::HashSet::new(),
            config_generation,
        }
    }

    /// Report scheduler roles after the UMAC tick. The snapshot describes control slots,
    /// independent of the current RF output power or a secondary carrier's use of TS1.
    fn publish_control_snapshot(&mut self, now: Instant) {
        if !self.control_snapshots_enabled || self.config.retirement().is_some() {
            return;
        }
        let Some(sink) = &self.telemetry else { return };
        let generation = sink.radio_snapshot_generation();
        let interval = if generation != self.control_snapshot_generation {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(5)
        };
        if self.control_snapshot_last_emit.is_some_and(|last| now.saturating_duration_since(last) < interval) {
            return;
        }
        let mcch_slots = std::iter::once(&self.channel_scheduler)
            .chain(&self.secondary_channel_schedulers)
            .filter_map(|scheduler| scheduler.mcch_timeslot().map(|ts| McchSlotInfo { carrier_num: scheduler.carrier_num(), ts }))
            .collect();
        sink.send(TelemetryEvent::CellControlSnapshot { cell: sink.cell_id(), generation, mcch_slots });
        self.control_snapshot_last_emit = Some(now);
        self.control_snapshot_generation = generation;
    }

    /// Replaces the cell's encryption context on UMAC and every scheduler. `new` sets it from the
    /// configuration; this is for tests and for a future key change at run time.
    pub fn set_cipher(&mut self, cipher: Option<std::sync::Arc<crate::aie::cipher::CellCipher>>) {
        self.channel_scheduler.set_cipher(cipher.clone());
        for sched in &mut self.secondary_channel_schedulers {
            sched.set_cipher(cipher.clone());
        }
        self.cipher = cipher;
    }

    /// Rebuild what was derived from the configuration at start-up (broadcast PDUs, scrambling
    /// code, cipher, the secondary carrier's number) after a live reload. The PHY retunes the SDR
    /// for a carrier change.
    fn refresh_config(&mut self) {
        let generation = self.config.config_generation();
        if generation == self.config_generation {
            return;
        }
        self.config_generation = generation;
        let precomps = Self::generate_precomps(&self.config);
        let c = self.config.config();
        self.control_snapshots_enabled = c.telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
        self.control_snapshot_last_emit = None;
        let scrambling_code = scrambler::tetra_scramb_get_init(c.net.mcc, c.net.mnc, c.cell.colour_code);
        self.channel_scheduler.set_precomps(precomps.clone());
        self.channel_scheduler.set_scrambling_code(scrambling_code);
        for sched in &mut self.secondary_channel_schedulers {
            sched.set_precomps(precomps.clone());
            sched.set_scrambling_code(scrambling_code);
            // A live carrier change keeps whether there is a secondary carrier (the reload restarts
            // otherwise), only its number may move.
            if let Some(secondary) = c.cell.secondary_carrier {
                sched.set_carrier_num(secondary);
            }
        }
        let cipher = crate::aie::effective(&c).map(|aie| {
            let carriers: Vec<u16> = [Some(c.cell.main_carrier), c.cell.secondary_carrier].into_iter().flatten().collect();
            std::sync::Arc::new(
                crate::aie::cipher::CellCipher::new(aie, &carriers, c.cell.location_area, c.cell.colour_code).with_config(self.config.clone()),
            )
        });
        self.set_cipher(cipher);
        self.set_next_air(None);
        tracing::info!("UMAC: configuration reloaded (generation {generation})");
    }

    fn cell_cipher_for(&self, c: &tetra_config::bluestation::StackConfig) -> Option<std::sync::Arc<crate::aie::cipher::CellCipher>> {
        crate::aie::effective(c).map(|aie| {
            let carriers: Vec<u16> = [Some(c.cell.main_carrier), c.cell.secondary_carrier].into_iter().flatten().collect();
            std::sync::Arc::new(
                crate::aie::cipher::CellCipher::new(aie, &carriers, c.cell.location_area, c.cell.colour_code).with_config(self.config.clone()),
            )
        })
    }

    fn set_next_air(&mut self, next: Option<(TdmaTime, PrecomputedUmacPdus, Option<std::sync::Arc<crate::aie::cipher::CellCipher>>)>) {
        self.next_air = next.as_ref().map(|(at, _, cipher)| (*at, cipher.clone()));
        self.channel_scheduler.set_next_air(next.clone());
        for sched in &mut self.secondary_channel_schedulers {
            sched.set_next_air(next.clone());
        }
    }

    /// A security change announced by MM (`StackState::air_change` with its slot): build the
    /// broadcast PDUs and cipher of the new settings and hand them to the schedulers, which switch
    /// on that downlink slot (EN 300 392-7 clause 4.5.5.6).
    fn follow_air_change(&mut self) {
        let planned = self.config.state_read().air_change.as_ref().and_then(|c| c.at.map(|at| (at, c.target.clone())));
        match planned {
            Some((at, target)) if self.next_air.as_ref().map(|(a, _)| *a) != Some(at) => {
                let mut c = (*self.config.config()).clone();
                c.security.aie = target;
                let precomps = Self::generate_precomps_for(&self.config, &c);
                let cipher = self.cell_cipher_for(&c);
                tracing::info!("UMAC: security change prepared for {}/{}/{}/{}", at.h, at.m, at.f, at.t);
                self.set_next_air(Some((at, precomps, cipher)));
            }
            None if self.next_air.is_some() => self.set_next_air(None),
            _ => {}
        }
    }

    /// The cipher of uplink slot `t`: after a planned security change the uplink keeps the old
    /// settings for two slots after the downlink switched (EN 300 392-7 clause 4.5.5.4).
    fn ul_cipher(&self, t: TdmaTime) -> Option<&std::sync::Arc<crate::aie::cipher::CellCipher>> {
        match &self.next_air {
            Some((at, cipher)) if t.diff(*at) >= crate::aie::cipher::UPLINK_OLD_KEY_SLOTS => cipher.as_ref(),
            _ => self.cipher.as_ref(),
        }
    }

    /// The downlink slot built next is past a planned security change.
    fn dl_switched(&self) -> bool {
        let t = self.dltime.add_timeslots(crate::umac::subcomp::bs_sched::MACSCHED_TX_AHEAD as i32);
        self.next_air.as_ref().is_some_and(|(at, _)| t.diff(*at) >= 0)
    }

    /// The cipher of the downlink slot built next.
    fn dl_cipher(&self) -> Option<&std::sync::Arc<crate::aie::cipher::CellCipher>> {
        match &self.next_air {
            Some((_, cipher)) if self.dl_switched() => cipher.as_ref(),
            _ => self.cipher.as_ref(),
        }
    }

    fn main_carrier(&self) -> u16 {
        self.config.config().cell.main_carrier
    }

    fn configured_carriers(&self) -> Vec<u16> {
        let cfg = self.config.config();
        [Some(cfg.cell.main_carrier), cfg.cell.secondary_carrier]
            .into_iter()
            .flatten()
            .collect()
    }

    fn scheduler_for_mut(&mut self, carrier_num: u16) -> &mut BsChannelScheduler {
        if carrier_num == self.main_carrier() {
            return &mut self.channel_scheduler;
        }
        if let Some(index) = self
            .secondary_channel_schedulers
            .iter()
            .position(|sched| sched.carrier_num() == carrier_num)
        {
            return &mut self.secondary_channel_schedulers[index];
        }
        // Should be unreachable with valid config (carrier_num always originates from a
        // configured carrier). Degrade to the primary scheduler instead of crashing UMAC live.
        tracing::error!(
            "UMAC: unknown carrier {}, no scheduler configured -- falling back to primary",
            carrier_num
        );
        &mut self.channel_scheduler
    }

    fn scheduler_for(&self, carrier_num: u16) -> &BsChannelScheduler {
        if carrier_num == self.main_carrier() {
            return &self.channel_scheduler;
        }
        match self
            .secondary_channel_schedulers
            .iter()
            .find(|sched| sched.carrier_num() == carrier_num)
        {
            Some(sched) => sched,
            None => {
                // Should be unreachable with valid config; degrade to primary rather than panic.
                tracing::error!(
                    "UMAC: unknown carrier {}, no scheduler configured -- falling back to primary",
                    carrier_num
                );
                &self.channel_scheduler
            }
        }
    }

    /// Precomputes SYNC, SYSINFO messages (and subfield variants) for faster TX msg building
    /// Precomputed PDUs are passed to scheduler
    /// Needs to be re-invoked if any network parameter changes
    pub fn generate_precomps(config: &SharedConfig) -> PrecomputedUmacPdus {
        Self::generate_precomps_for(config, &config.config())
    }

    /// The broadcast PDUs of config `c` (the cell's config, or the one a planned security change
    /// switches to); `config` gives the run-time state.
    fn generate_precomps_for(config: &SharedConfig, c: &tetra_config::bluestation::StackConfig) -> PrecomputedUmacPdus {

        // Security part of the broadcast (AIE service bit, extended services element).
        let (aie_service, mut ext_services) = crate::aie::sysinfo_security_of(c);
        // Advertise the WAP-IP / data-priority service to Openwave terminals when the packet-data
        // gateway is enabled: the MSB of the extended-services section_data (spec §6.3). Driven by
        // the single WAP master switch so the advertisement always matches the running gateway.
        let wap = c.cell.wap_enabled();
        if wap {
            ext_services.section_data |= 0x40;
        }

        let def_access = SysinfoDefaultDefForAccessCodeA {
            imm: 8,
            wt: 5,
            nu: 5,
            fl_factor: false,
            ts_ptr: 0,
            min_pdu_prio: 0,
        };

        let sysinfo1 = MacSysinfo {
            main_carrier: c.cell.main_carrier,
            freq_band: c.cell.freq_band,
            freq_offset_index: FreqInfo::freq_offset_hz_to_id(c.cell.freq_offset_hz)
                .unwrap_or_else(|| panic!(
                    "Invalid [cell] freq_offset_hz = {} Hz. TETRA only allows 0, +6250, -6250, or +12500 Hz (ETSI freq offset IDs). Fix the config.",
                    c.cell.freq_offset_hz
                )),
            duplex_spacing: c.cell.duplex_spacing_id,
            reverse_operation: c.cell.reverse_operation,
            num_of_csch: 0, // Common secondary control channels
            ms_txpwr_max_cell: c.cell.ms_txpwr_max_cell,
            rxlev_access_min: c.cell.rxlev_access_min(), // [cell_info] rxlev_access_min_dbm, default -110 dBm
            access_parameter: 7, // -39 dBm (MS open-loop power control setpoint)
            radio_dl_timeout: 3, // 432 timeslots (~6s radio link timeout)
            cck_id: None,
            hyperframe_number: Some(0), // Updated dynamically in scheduler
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
            cck_id: None,
            hyperframe_number: Some(0), // Updated dynamically in scheduler
            option_field: SysinfoOptFieldFlag::ExtServicesBroadcast,
            ts_common_frames: None,
            default_access_code: None,
            ext_services: Some(ext_services),
        };

        let system_wide_services = Self::get_system_wide_services_state(config);
        let mle_sysinfo_pdu = DMleSysinfo {
            location_area: c.cell.location_area,
            subscriber_class: c.cell.subscriber_class,
            bs_service_details: BsServiceDetails {
                registration: c.cell.registration,
                deregistration: c.cell.deregistration,
                priority_cell: c.cell.priority_cell,
                no_minimum_mode: c.cell.no_minimum_mode,
                migration: c.migration_supported(),
                system_wide_services,
                voice_service: c.cell.voice_service,
                circuit_mode_data_service: c.cell.circuit_mode_data_service,
                // SNDCP and the advanced link are advertised whenever the WAP gateway is on; a
                // radio needs BOTH to start packet data, so enabling WAP implies both.
                sndcp_service: wap,
                aie_service: c.cell.aie_service || aie_service,
                advanced_link: c.cell.advanced_link || wap,
            },
        };

        // Confirm in the log what packet-data-relevant capabilities the cell advertises in SYSINFO.
        // A radio that wants advanced-link packet data (class_of_ms.original_advanced_link=1) needs
        // BOTH sndcp_service AND advanced_link advertised, or it won't start the SNDCP procedure.
        tracing::info!(
            "SYSINFO advertising: sndcp_service={} advanced_link={} voice_service={} circuit_mode_data={} (wap_gateway={})",
            wap,
            c.cell.advanced_link || wap,
            c.cell.voice_service,
            c.cell.circuit_mode_data_service,
            wap
        );

        let mac_sync_pdu = MacSync {
            system_code: c.cell.system_code,
            colour_code: c.cell.colour_code,
            time: TdmaTime::default(), // replaced dynamically in scheduler
            sharing_mode: c.cell.sharing_mode,
            ts_reserved_frames: c.cell.ts_reserved_frames,
            u_plane_dtx: c.cell.u_plane_dtx,
            frame_18_ext: c.cell.frame_18_ext,
        };

        let mle_sync_pdu = DMleSync {
            mcc: c.net.mcc,
            mnc: c.net.mnc,
            // Per ETSI EN 300 392-2 Table 18.17:
            // 0 = no broadcast, 1 = broadcast+enquiry, 2 = broadcast only, 3 = reserved
            // Hardcoded to 2 (broadcast only) to match BlueStation v0.5.9 behavior —
            // required for Motorola terminals (MXP600, MTM800E, MTM5400) to accept
            // and display network time/date received via D-NWRK-BROADCAST.
            // Driving this from config (c.cell.neighbor_cell_broadcast) caused a
            // regression where missing config field → unwrap_or(0) → terminals ignore broadcast.
            neighbor_cell_broadcast: 2,
            cell_load_ca: 0, // TODO implement dynamic setting. 0 = info unavailable
            late_entry_supported: c.cell.late_entry_supported,
        };

        PrecomputedUmacPdus {
            mac_sysinfo1: sysinfo1,
            mac_sysinfo2: sysinfo2,
            mle_sysinfo: mle_sysinfo_pdu,
            mac_sync: mac_sync_pdu,
            mle_sync: mle_sync_pdu,
        }
    }

    /// Retrieve currently set value of system-wide services. If SwMI is active, this governs connection state
    /// Otherwise, value from config is used.
    fn get_system_wide_services_state(config: &SharedConfig) -> bool {
        let cfg = config.config();
        if cfg.brew.is_some() {
            config.state_read().network_connected
        } else {
            cfg.cell.system_wide_services
        }
    }

    fn refresh_system_wide_services(&mut self) {
        let is_effective = Self::get_system_wide_services_state(&self.config);
        if is_effective != self.system_wide_services {
            self.system_wide_services = is_effective;
            self.channel_scheduler.set_system_wide_services_state(is_effective);
            for scheduler in &mut self.secondary_channel_schedulers {
                scheduler.set_system_wide_services_state(is_effective);
            }

            // Should already be signalled at SwMI interface level
            tracing::debug!("UmacBs: system_wide_services {}", if is_effective { "ENABLED" } else { "DISABLED" });
        }
    }

    /// The timeslot a channel allocation assigns as a packet data channel, if it is one. A traffic
    /// allocation always carries a usage marker; the one SNDCP attaches to an SN-DATA TRANSMIT
    /// RESPONSE has none, replaces the current channel and names slots on the main carrier. The
    /// highest one is the timeslot of the channel, others below it make it wider.
    fn pdch_timeslot(&self, chan_alloc: &CmceChanAllocReq) -> Option<u8> {
        if chan_alloc.usage.is_some() || chan_alloc.alloc_type != ChanAllocType::Replace {
            return None;
        }
        if chan_alloc.carrier.is_some_and(|c| c != self.main_carrier()) {
            return None;
        }
        chan_alloc.timeslots.iter().rposition(|&set| set).map(|i| i as u8 + 1)
    }

    /// Tells the MSs whose packet data channel a call has made narrower which timeslots are left (TS
    /// 100 392-2 clause 23.5.4.2.1 a). It has to reach them within N.208 = 3 frames, or they take the
    /// whole channel for gone when they see the call on their slot (clause 23.5.6.1.1).
    fn announce_narrowed_packet_channels(&mut self) {
        for (issi, timeslots) in self.channel_scheduler.take_pdch_narrowed() {
            let addr = TetraAddress::issi(issi);
            let alloc = CmceChanAllocReq {
                usage: None,
                carrier: None,
                timeslots,
                alloc_type: ChanAllocType::Replace,
                ul_dl_assigned: UlDlAssignment::Both,
                cell_change: false,
            };
            let Some(chan_alloc_element) = self.cmce_to_mac_chanalloc(&alloc, self.main_carrier()) else {
                continue;
            };
            let mut pdu = MacResource {
                fill_bits: false,
                pos_of_grant: 0,
                encryption_mode: self.dl_encryption_mode(addr),
                random_access_flag: false,
                length_ind: 0,
                addr: Some(addr),
                event_label: None,
                usage_marker: None,
                power_control_element: None,
                slot_granting_element: None,
                chan_alloc_element: Some(chan_alloc_element),
            };
            pdu.update_len_and_fill_ind(0);
            self.channel_scheduler.pdch_enqueue_first(issi, pdu);
        }
    }

    /// How a radio changes between receiving and transmitting, from its class of MS
    fn turnaround(&self, issi: u32) -> Turnaround {
        match self.config.state_read().radio_classes.get(&issi) {
            Some(class) if class.duplex => Turnaround::Duplex,
            Some(class) if class.fast_switching => Turnaround::Fast,
            _ => Turnaround::Slow,
        }
    }

    /// Lets the LLC know how many timeslots the packet data channels have, so that it hands down
    /// enough segments to fill them.
    fn publish_packet_channel_widths(&mut self) {
        let unchanged = {
            let state = self.config.state_read();
            self.channel_scheduler.pdch_widths().count() == state.packet_channel_widths.len()
                && self.channel_scheduler.pdch_widths().all(|(issi, width)| state.packet_channel_widths.get(&issi) == Some(&width))
        };
        if !unchanged {
            let widths = self.channel_scheduler.pdch_widths().collect();
            self.config.state_write().packet_channel_widths = widths;
        }
    }

    fn validate_chan_alloc(&self, chan_alloc: &CmceChanAllocReq, carrier_num: u16) -> bool {
        if chan_alloc.alloc_type == ChanAllocType::ReplaceWithCarrierSignalling {
            tracing::warn!(
                "UmacBs: rejecting channel allocation with CSS semantics for ordinary traffic carrier={} ts_bitmap={:?}",
                carrier_num,
                chan_alloc.timeslots
            );
            return false;
        }

        if carrier_num == self.main_carrier() && chan_alloc.timeslots[0] {
            tracing::warn!(
                "UmacBs: rejecting ordinary traffic allocation on main carrier TS1 carrier={} ts_bitmap={:?}",
                carrier_num,
                chan_alloc.timeslots
            );
            return false;
        }

        true
    }

    /// An individually addressed acknowledged basic link PDU (BL-ADATA / BL-DATA, clause 21.2.1)
    /// whose channel allocation moves the MS off its current channel.
    fn moves_ms_awaiting_l2_ack(pdu: &MacResource, sdu: &BitBuffer) -> bool {
        let moves = pdu
            .chan_alloc_element
            .as_ref()
            .is_some_and(|ca| matches!(ca.alloc_type, ChanAllocType::Replace | ChanAllocType::ReplaceWithCarrierSignalling));
        let individual = pdu.addr.is_some_and(|a| a.ssi_type != SsiType::Gssi);
        let acknowledged = sdu
            .peek_bits_startoffset(0, 4)
            .and_then(|t| LlcPduType::try_from(t).ok())
            .is_some_and(|t| matches!(t, LlcPduType::BlAdata | LlcPduType::BlData | LlcPduType::BlAdataFcs | LlcPduType::BlDataFcs));
        moves && individual && acknowledged
    }

    fn cmce_to_mac_chanalloc(&self, chan_alloc: &CmceChanAllocReq, carrier_num: u16) -> Option<ChanAllocElement> {
        if !self.validate_chan_alloc(chan_alloc, carrier_num) {
            return None;
        }

        // We grant clch permission for Replace and Additional allocations on the uplink
        let clch_permission = (chan_alloc.alloc_type == ChanAllocType::Replace || chan_alloc.alloc_type == ChanAllocType::Additional)
            && (chan_alloc.ul_dl_assigned == UlDlAssignment::Ul || chan_alloc.ul_dl_assigned == UlDlAssignment::Both);
        Some(ChanAllocElement {
            alloc_type: chan_alloc.alloc_type,
            ts_assigned: chan_alloc.timeslots,
            ul_dl_assigned: chan_alloc.ul_dl_assigned,
            clch_permission,
            cell_change_flag: false,
            carrier_num,
            ext: None,
            // Explicit MPN 1 (ETSI EN 300 392-2 clause 9.6). With mon_pattern=0 +
            // frame18_mon_pattern=0, some MSs (Sepura SRP2000) interrupt UL sync during long
            // continuous PTT (~8-9s+) until UL-inactivity fires. Motorola unaffected by 0.
            mon_pattern: 1,
            frame18_mon_pattern: None,
        })
    }

    /// MAC channel allocation for a channel on another cell, for announced cell reselection type 1
    /// (TS 100 392-2 clause 23.5.4.1): "cell change flag" set and the timeslot bit map in the
    /// numbering of the new cell. The carrier is given without extended carrier numbering, so the
    /// MS reads it in the band plan of the current cell (clause 21.5.2); the caller only asks for
    /// a cell that uses the same band plan.
    fn cell_change_chanalloc(chan_alloc: &CmceChanAllocReq) -> Option<ChanAllocElement> {
        let Some(carrier_num) = chan_alloc.carrier.filter(|c| *c < 4096) else {
            tracing::warn!("cell_change_chanalloc: no carrier for the other cell in {:?}", chan_alloc);
            return None;
        };
        if !chan_alloc.timeslots.iter().any(|&set| set) {
            tracing::warn!("cell_change_chanalloc: no timeslot in {:?}", chan_alloc);
            return None;
        }
        let clch_permission = (chan_alloc.alloc_type == ChanAllocType::Replace || chan_alloc.alloc_type == ChanAllocType::Additional)
            && (chan_alloc.ul_dl_assigned == UlDlAssignment::Ul || chan_alloc.ul_dl_assigned == UlDlAssignment::Both);
        Some(ChanAllocElement {
            alloc_type: chan_alloc.alloc_type,
            ts_assigned: chan_alloc.timeslots,
            ul_dl_assigned: chan_alloc.ul_dl_assigned,
            clch_permission,
            cell_change_flag: true,
            carrier_num,
            ext: None,
            mon_pattern: 1,
            frame18_mon_pattern: None,
        })
    }

    /// The clear STCH block(s) for one stolen slot, see [`crate::umac::subcomp::bs_sched::build_stch`].
    fn build_stch(
        mac_pdu: MacResource,
        sdu: &mut BitBuffer,
        chan_alloc: Option<ChanAllocElement>,
    ) -> Option<(BitBuffer, Option<BitBuffer>)> {
        crate::umac::subcomp::bs_sched::build_stch(mac_pdu, sdu, chan_alloc, None)
    }

    /// Convenience function to send a TMA-REPORT.ind
    fn send_tma_report_ind(queue: &mut MessageQueue, handle: Todo, report: TmaReport) {
        let tma_report_ind = TmaReportInd {
            req_handle: handle,
            report,
        };
        let msg = SapMsg {
            sap: Sap::TmaSap,
            src: TetraEntity::Umac,
            dest: TetraEntity::Llc,
            msg: SapMsgInner::TmaReportInd(tma_report_ind),
        };
        queue.push_back(msg);
    }

    fn rx_tmv_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tmv_prim");
        match message.msg {
            SapMsgInner::TmvUnitdataInd(_) => {
                self.rx_tmv_unitdata_ind(queue, message);
            }
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        }
    }

    pub fn rx_tmv_unitdata_ind(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        tracing::trace!("rx_tmv_unitdata_ind: {:?}", prim.logical_channel);

        match prim.logical_channel {
            LogicalChannel::SchF => {
                // Full slot signalling — must be a full block. A mismatched block_num
                // would indicate a PHY/LMAC routing problem; drop and log instead of
                // asserting so a single odd block can't take down the cell.
                if prim.block_num != PhyBlockNum::Both {
                    tracing::warn!(
                        "rx_tmv_unitdata_ind: {:?} with unexpected block_num {:?}, dropping",
                        prim.logical_channel,
                        prim.block_num
                    );
                    return;
                }
                self.rx_tmv_sch(queue, message);
            }
            LogicalChannel::Stch | LogicalChannel::SchHu => {
                // Half slot signalling
                if !matches!(prim.block_num, PhyBlockNum::Block1 | PhyBlockNum::Block2) {
                    tracing::warn!(
                        "rx_tmv_unitdata_ind: {:?} with unexpected block_num {:?}, dropping",
                        prim.logical_channel,
                        prim.block_num
                    );
                    return;
                }
                self.rx_tmv_sch(queue, message);
            }
            // Any other logical channel reaching here is a routing error. Log and drop
            // rather than unreachable!()-panicking on wire-derived data.
            other => {
                tracing::warn!("rx_tmv_unitdata_ind: unhandled logical channel {:?}, dropping", other);
            }
        }
    }

    /// Receive signalling (SCH, or STCH / BNCH)
    pub fn rx_tmv_sch(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_tmv_sch");

        // Iterate until no more messages left in mac block
        loop {
            // let (lchan, block_num) = match &message.msg {
            //     SapMsgInner::TmvUnitdataInd(prim) => (prim.logical_channel, prim.block_num),
            //     _ => { tracing::warn!("unhandled match variant, ignoring"); }
            // };

            // Handle STCH MAC-DATA spanning block1+block2 (length_ind=0b111110)
            // if lchan == LogicalChannel::Stch {
            //     if block_num == PhyBlockNum::Block2 {
            //         if let Some(pending) = self.pending_stch.take() {
            //             self.rx_stch_second_half(queue, &mut message, pending);
            //             break;
            //         }
            //     } else if self.pending_stch.is_some() {
            //         tracing::warn!(
            //             "rx_tmv_sch: pending STCH second-half but got {:?} on ts {}",
            //             block_num,
            //             message.dltime.t
            //         );
            //         self.pending_stch = None;
            //     }
            // }

            // Extract info from inner block
            let SapMsgInner::TmvUnitdataInd(prim) = &message.msg else {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            };
            let Some(bits) = prim.pdu.peek_bits(3) else {
                tracing::warn!("insufficient bits: {}", prim.pdu.dump_bin());
                return;
            };
            let orig_start = prim.pdu.get_raw_start();
            let lchan = prim.logical_channel;

            // Clause 21.4.1; handling differs between SCH_HU and others
            match lchan {
                LogicalChannel::SchF | LogicalChannel::Stch => {
                    // First two bits are MAC PDU type
                    let Ok(pdu_type) = MacPduType::try_from(bits >> 1) else {
                        tracing::warn!("invalid pdu type: {}", bits >> 1);
                        return;
                    };

                    match pdu_type {
                        MacPduType::MacResourceMacData => {
                            self.rx_mac_data(queue, &mut message);
                        }
                        MacPduType::MacFragMacEnd => {
                            // Also need third bit; designates mac-frag versus mac-end
                            if bits & 1 == 0 {
                                self.rx_mac_frag_ul(queue, &mut message);
                            } else {
                                self.rx_mac_end_ul(queue, &mut message);
                            }
                        }
                        MacPduType::SuppMacUSignal => {
                            // STCH determines which subtype is relevant
                            if lchan == LogicalChannel::Stch {
                                self.rx_ul_mac_u_signal(queue, &mut message);
                            } else {
                                // Supplementary MAC PDU type
                                if bits & 1 == 0 {
                                    self.rx_ul_mac_u_blck(queue, &mut message);
                                } else {
                                    tracing::warn!("unexpected supplementary PDU type")
                                }
                            }
                        }
                        _ => {
                            tracing::warn!("unknown pdu type: {}", pdu_type);
                        }
                    }
                }
                LogicalChannel::SchHu => {
                    // Need only 1 bit for a single subtype distinction
                    let pdu_type = (bits >> 2) & 1;
                    match pdu_type {
                        0 => self.rx_mac_access(queue, &mut message),
                        1 => self.rx_mac_end_hu(queue, &mut message),
                        _ => {
                            tracing::warn!("unhandled match variant, ignoring");
                        }
                    }
                }

                _ => {
                    tracing::warn!("unknown logical channel: {:?}", lchan);
                }
            }

            // Check if end of message reached by re-borrowing inner
            // If start was not updated, we also consider it end of message
            // What is shorter than the null PDU of this channel is fill bits (clause 23.4.3.3, note 2)
            let null_pdu_len = if lchan == LogicalChannel::SchHu { 36 } else { 37 };
            if let SapMsgInner::TmvUnitdataInd(prim) = &message.msg {
                if prim.pdu.get_raw_start() != orig_start && prim.pdu.get_len() >= null_pdu_len {
                    tracing::trace!("orig {} now {}", orig_start, prim.pdu.get_raw_start());
                    tracing::trace!(
                        "rx_tmv_unitdata_ind_sch: Remaining {} bits: {:?}",
                        prim.pdu.get_len_remaining(),
                        prim.pdu.dump_bin_full(true)
                    );
                } else {
                    tracing::trace!("rx_tmv_unitdata_ind_sch: End of message reached");
                    break;
                }
            }
        }
    }

    /// Takes note that an uplink PDU of `addr` came in on the slot `at`: on its packet data channel
    /// it keeps the MS there, elsewhere it can show that the MS has left that channel. SNDCP learns
    /// about that before the PDU goes up.
    fn note_packet_channel_uplink(
        &mut self,
        queue: &mut MessageQueue,
        carrier_num: u16,
        at: TdmaTime,
        addr: TetraAddress,
        random_access: bool,
    ) {
        // Packet data channels are on the main carrier. A USSI is not an SSI of this network.
        if carrier_num != self.main_carrier() || addr.ssi_type == SsiType::Ussi {
            return;
        }
        self.channel_scheduler.pdch_note_uplink(at, addr.ssi, random_access);
        self.report_left_packet_channel(queue);
    }

    /// Tells SNDCP which MSs have left their packet data channel without having been released.
    fn report_left_packet_channel(&mut self, queue: &mut MessageQueue) {
        for issi in self.channel_scheduler.take_pdch_left() {
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Umac,
                dest: TetraEntity::Sndcp,
                msg: SapMsgInner::MsLeftPacketChannel { issi },
            });
        }
    }

    /// Answers the reservation requirement of an uplink PDU that came in on the slot `at`. Returns
    /// true if a grant is queued for the next downlink slot. On a packet data channel the scheduler
    /// answers by itself, and there it also counts that a PDU has no such requirement.
    fn answer_reservation_requirement(
        &mut self,
        carrier_num: u16,
        at: TdmaTime,
        addr: TetraAddress,
        requirement: Option<ReservationRequirement>,
        starts_fragmentation: bool,
        random_access: bool,
    ) -> bool {
        let scheduler = self.scheduler_for_mut(carrier_num);
        if scheduler.pdch_note_capacity(at, addr, requirement, starts_fragmentation, random_access) {
            return false;
        }
        let Some(requirement) = requirement else {
            return false;
        };
        let Some((grant, usage_marker)) = scheduler.ul_process_cap_req(at.t, addr, &requirement) else {
            tracing::warn!("answer_reservation_requirement: no grant for {} asking for {:?}", addr, requirement);
            return false;
        };
        // Schedule grant — marker propagates into the MAC-RESOURCE ACK
        // so the MS can tag its reservation when continuing the burst.
        scheduler.dl_enqueue_grant(at.t, addr, grant, usage_marker);
        true
    }

    fn rx_mac_data(&mut self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_mac_data");
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        assert!(prim.pdu.get_pos() == 0); // We should be at the start of the MAC PDU
        let carrier_num = prim.carrier_num;

        let pdu = match MacData::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacData: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Get addr, either from pdu addr field or by resolving the event label
        if pdu.event_label.is_some() {
            unimplemented_log!("event labels not implemented");
            return;
        }
        // A well-formed MAC PDU must carry either addr or event_label. We already
        // returned for event_label above; if addr is also missing the PDU is malformed
        // — drop it instead of panicking on .unwrap().
        let Some(addr) = pdu.addr else {
            tracing::warn!("UMAC: rx_mac_data: PDU has neither addr nor event_label; dropping");
            return;
        };
        // An encrypted PDU carries the ESI instead of the SSI (TS 100 392-7 clause 4.2.6).
        let Some(addr) = self.ul_resolve_esi(addr, pdu.encrypted) else {
            return;
        };
        self.note_encrypting(addr, pdu.encrypted);
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago.
        self.note_packet_channel_uplink(queue, carrier_num, msg_dltime, addr, false);

        let (mut pdu_len_bits, is_frag_start, second_half_stolen, is_null_pdu) = {
            if let Some(len_ind) = pdu.length_ind {
                // We have a length ind, either clear length or a fragmentation start
                match len_ind {
                    0b000000 => {
                        // Null PDU
                        (if pdu.event_label.is_some() { 23 } else { 37 }, false, false, true)
                    }
                    0b000010..0b111000 => (len_ind as usize * 8, false, false, false),
                    0b111110 => {
                        // Second half stolen. Should be in STCH
                        (prim.pdu.get_len(), false, true, false)
                    }
                    0b111111 => {
                        // Start of fragmentation
                        (prim.pdu.get_len(), true, false, false)
                    }
                    _ => {
                        tracing::warn!("UMAC: rx_mac_data: unexpected length_ind {:#08b}, dropping PDU", len_ind);
                        return;
                    }
                }
            } else {
                // We have a capacity request — per spec, MacData with cap_req must
                // carry frag_flag. If a malformed PDU arrives without it, fall back to
                // frag_flag=false rather than panic.
                let frag_flag = pdu.frag_flag.unwrap_or_else(|| {
                    tracing::warn!("rx_mac_data: cap_req PDU missing frag_flag; assuming false");
                    false
                });
                tracing::trace!("rx_mac_data: cap_req {}", if frag_flag { "with frag_start" } else { "" });
                (prim.pdu.get_len(), frag_flag, false, false)
            }
        };

        if second_half_stolen {
            tracing::debug!("rx_mac_data: STCH 2nd half stolen");
            self.signal_lmac_second_half_stolen(queue, carrier_num, self.dltime.add_timeslots(-2));
        }

        // Truncate len if past end (okay with standard)
        if pdu_len_bits > prim.pdu.get_len() {
            tracing::debug!("truncating MAC-DATA len from {} to {}", pdu_len_bits, prim.pdu.get_len());
            pdu_len_bits = prim.pdu.get_len() as usize;
        }

        // Strip fill bits. Maintain original end to allow for later parsing of a second mac block
        tracing::trace!("rx_mac_data: {}", prim.pdu.dump_bin_full(true));
        let num_fill_bits = {
            if pdu.fill_bits {
                fillbits::removal::get_num_fill_bits(&prim.pdu, pdu_len_bits, is_null_pdu)
            } else {
                0
            }
        };
        pdu_len_bits -= num_fill_bits;
        let orig_end = prim.pdu.get_raw_end();
        prim.pdu.set_raw_end(prim.pdu.get_raw_start() + pdu_len_bits);
        tracing::trace!(
            "rx_mac_data: pdu: {} sdu: {} fb: {}: {}",
            pdu_len_bits,
            prim.pdu.get_len_remaining(),
            num_fill_bits,
            prim.pdu.dump_bin_full(true)
        );

        if is_null_pdu {
            // TODO not sure if there is scenarios in which we want to pass a null pdu to the LLC
            // tracing::warn!("rx_mac_data: Null PDU not passed to LLC");
            self.answer_reservation_requirement(carrier_num, msg_dltime, addr, None, false, false);
            return;
        }

        // Decrypt the TM-SDU (the header stays clear) with this slot's uplink key stream.
        if pdu.encrypted {
            let msg_time = self.dltime.add_timeslots(-2);
            let offset = Self::ul_kss_offset(prim.logical_channel, prim.block_num);
            if !self.ul_decrypt(&mut prim.pdu, carrier_num, msg_time, offset, addr.ssi) {
                return;
            }
        }

        // Handle reservation if present
        self.answer_reservation_requirement(carrier_num, msg_dltime, addr, pdu.reservation_req, is_frag_start, false);

        tracing::debug!("rx_mac_data: {}", prim.pdu.dump_bin_full(true));
        if is_frag_start {
            // Fragmentation start, add to defragmenter
            self.defrag.insert_first(&mut prim.pdu, msg_dltime, addr, pdu.encrypted.then_some(1));
        } else {
            // Pass directly to LLC
            let sdu = {
                if prim.pdu.get_len_remaining() == 0 {
                    None // No more data in this block
                } else {
                    // TODO FIXME should not copy here but take ownership
                    // Copy inner part, without MAC header or fill bits
                    Some(BitBuffer::from_bitbuffer_pos(&prim.pdu))
                }
            };

            if sdu.is_some() {
                // We have an SDU for the LLC, deliver it.
                let m = SapMsg {
                    sap: Sap::TmaSap,
                    src: TetraEntity::Umac,
                    dest: TetraEntity::Llc,

                    msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                        carrier_num: prim.carrier_num,
                        pdu: sdu,
                        main_address: addr,
                        scrambling_code: prim.scrambling_code,
                        link_id: msg_dltime.t as u32,
                        endpoint_id: 0,        // TODO FIXME
                        new_endpoint_id: None, // TODO FIXME
                        css_endpoint_id: None, // TODO FIXME
                        air_interface_encryption: pdu.encrypted as Todo,
                        chan_change_response_req: false,
                        chan_change_handle: None,
                        chan_info: None,
                    }),
                };
                queue.push_back(m);
            } else if pdu.reservation_req.is_some() {
                tracing::debug!("rx_mac_data: {} only asks for capacity, nothing for the LLC", addr);
            } else {
                // Either this is a null pdu or we are at the end of the block
                // For now, we don't deliver this. However, important data may need to be signalled upwards
                tracing::warn!("rx_mac_data: empty PDU not passed to LLC");
            }
        }

        // Since this is not a null pdu, more MAC PDUs may follow
        // This allows parent function to continue parsing
        prim.pdu.set_raw_end(orig_end);
        prim.pdu.set_raw_pos(prim.pdu.get_raw_start() + pdu_len_bits + num_fill_bits);
        prim.pdu.set_raw_start(prim.pdu.get_raw_pos());
    }

    fn rx_mac_access(&mut self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_mac_access");
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        assert!(prim.pdu.get_pos() == 0); // We should be at the start of the MAC PDU
        let carrier_num = prim.carrier_num;

        let pdu = match MacAccess::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                // A candidate UL burst that isn't a valid MAC-ACCESS — typically a false-positive
                // training-sequence detection or a noise-corrupted burst. Dropped; normal on RF.
                tracing::debug!("Failed parsing MacAccess: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Resolve event label (if supplied)
        let addr = if let Some(_label) = pdu.event_label {
            tracing::warn!("event labels not implemented");
            return;
        } else if let Some(addr) = pdu.addr {
            addr
        } else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        // An encrypted PDU carries the ESI instead of the SSI (TS 100 392-7 clause 4.2.6).
        let Some(addr) = self.ul_resolve_esi(addr, pdu.encrypted) else {
            return;
        };
        self.note_encrypting(addr, pdu.encrypted);
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago.
        // Random access, unless the subslot was reserved for this radio (clause 23.5.2)
        let random_access = self.scheduler_for(carrier_num).ul_get_slot_owner(msg_dltime, prim.block_num) != Some(addr.ssi);
        self.note_packet_channel_uplink(queue, carrier_num, msg_dltime, addr, random_access);

        // Compute len and extract flags
        let mut pdu_len_bits;
        if let Some(length_ind) = pdu.length_ind {
            if length_ind == 0 {
                // Null PDU
                if pdu.event_label.is_some() {
                    // Short event label present
                    pdu_len_bits = 22; // 22 bits for event label
                } else {
                    // SSI
                    pdu_len_bits = 36;
                }
            } else {
                // Full length ind
                pdu_len_bits = length_ind as usize * 8;
            }
        } else {
            // No length ind, we have capacity request. Fill slot.
            pdu_len_bits = prim.pdu.get_len();
        }
        if pdu_len_bits > prim.pdu.get_len() {
            tracing::debug!("truncating MAC-ACCESS len from {} to {}", pdu_len_bits, prim.pdu.get_len());
            pdu_len_bits = prim.pdu.get_len();
        }

        // Strip fill bits. Maintain original end to allow for later parsing of a second mac block
        // tracing::trace!("rx_mac_access: {}", prim.pdu.dump_bin_full(true));
        let num_fill_bits = if pdu.fill_bits {
            fillbits::removal::get_num_fill_bits(&prim.pdu, pdu_len_bits, pdu.is_null_pdu())
        } else {
            0
        };
        pdu_len_bits -= num_fill_bits;
        let orig_end = prim.pdu.get_raw_end();
        prim.pdu.set_raw_end(prim.pdu.get_raw_start() + pdu_len_bits);
        tracing::trace!(
            "rx_mac_access: pdu: {} sdu: {} fb: {}: {}",
            pdu_len_bits,
            prim.pdu.get_len_remaining(),
            num_fill_bits,
            prim.pdu.dump_bin_full(true)
        );

        if pdu.is_null_pdu() {
            // tracing::warn!("rx_mac_access: Null PDU not passed to LLC");
            self.answer_reservation_requirement(carrier_num, msg_dltime, addr, None, false, random_access);
            return;
        }

        // The common random-access acknowledgement below is for signalling slots only. On an
        // already active traffic timeslot it is never queued here: a queued acknowledgement that
        // misses its slot is remembered and makes the next stolen downlink MAC-RESOURCE carry
        // random_access_flag=true, which some radios reject during call setup. A random access on
        // the assigned channel is acknowledged further down, in a way that cannot outlive its slot.
        // A secondary carrier has no MCCH, so it carries no common control. The two carriers are
        // adjacent (25 kHz apart) and a single uplink burst leaks into both demodulators, so a
        // radio's common-control random access (registration, call request) transmitted on the main
        // carrier is also decoded here, tagged with this carrier. Processing it issues a conflicting
        // grant on an MCCH-less carrier and the follow-up signalling (e.g. U-LOCATION-UPDATE-DEMAND)
        // is then dropped for want of a signalling context, so the radio loops re-registering. Only
        // honour random access on this carrier when it belongs to an active traffic circuit on the
        // slot (genuine in-call FACCH/STCH signalling), never fresh common control.
        if !self.scheduler_for(carrier_num).allow_mcch()
            && !self.scheduler_for(carrier_num).circuit_is_active(Direction::Dl, msg_dltime.t)
        {
            tracing::debug!(
                "rx_mac_access: ignoring common-control random access from {} on carrier={} ts{} (no MCCH, no active circuit)",
                addr, carrier_num, msg_dltime.t
            );
            return;
        }
        if !self.scheduler_for(carrier_num).circuit_is_active(Direction::Dl, msg_dltime.t) {
            // On a packet data channel nearly every access is reserved. That is not acknowledged
            // (clause 23.5.2), and an acknowledgement would take the room of the downlink data.
            if random_access || !self.scheduler_for(carrier_num).is_pdch(msg_dltime.t) {
                self.scheduler_for_mut(carrier_num).dl_enqueue_random_access_ack(msg_dltime.t, addr);
            }
        } else {
            tracing::trace!(
                "rx_mac_access: no common random-access ack on active DL traffic ts {} for {}",
                msg_dltime.t,
                addr
            );
        }

        // Notify MM of RSSI for this MS so it can be stored per-subscriber.
        // Only sent when RSSI is a finite value (i.e. demodulator calculated it). Not for a USSI:
        // that is a migrating radio's home ISSI, not an SSI of this network (TS 100 392-2 clause
        // 23.4.1.2.5), and must not be taken for one of its radios.
        if prim.rssi_dbfs.is_finite() && addr.ssi_type != SsiType::Ussi {
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Umac,
                dest: TetraEntity::Mm,
                msg: SapMsgInner::MsRssiUpdate {
                    issi: addr.ssi,
                    rssi_dbfs: prim.rssi_dbfs,
                },
            });
        }

        // Decrypt the TM-SDU (the header stays clear) with this slot's uplink key stream.
        if pdu.encrypted {
            let msg_time = self.dltime.add_timeslots(-2);
            let offset = Self::ul_kss_offset(prim.logical_channel, prim.block_num);
            if !self.ul_decrypt(&mut prim.pdu, carrier_num, msg_time, offset, addr.ssi) {
                return;
            }
        }

        // A MAC-ACCESS in a subslot of an active traffic timeslot that was not reserved for this
        // radio is a random access on the assigned channel (clauses 23.5.1.4.12 and 23.5.1). The
        // radio repeats it until a MAC-RESOURCE with the random access flag answers it (clause
        // 23.5.1.4.8); a listener sending an SDS in a call otherwise retried until it gave up and
        // left the call. This holds with or without a capacity request: a listener that only
        // acknowledges a downlink message (a stand-alone BL-ACK) repeated it five times. The flag
        // goes only into the MAC-RESOURCE that carries the grant, or into its own MAC-RESOURCE
        // when there is no grant, and is dropped with it (see above for why it must not land on
        // later in-call signalling). Reserved access (clause 23.5.2) is not acknowledged.
        // The radio may be continuing an access it began on the MCCH and whose acknowledgement it
        // missed because a channel allocation sent it here first (clause 23.5.1.4.11).
        let ra_on_assigned_channel = self.scheduler_for(carrier_num).circuit_is_active(Direction::Dl, msg_dltime.t) && random_access;

        // Handle reservation if present
        let granted =
            self.answer_reservation_requirement(carrier_num, msg_dltime, addr, pdu.reservation_req, pdu.is_frag_start(), random_access);
        if pdu.reservation_req.is_some() {
            if granted && ra_on_assigned_channel {
                self.scheduler_for_mut(carrier_num)
                    .dl_enqueue_grant_random_access_ack(msg_dltime.t, addr);
            }
        } else if ra_on_assigned_channel && self.scheduler_for(carrier_num).is_hangtime(msg_dltime.t) {
            // Without a grant the acknowledgement is a MAC-RESOURCE of its own, which only goes
            // out while the downlink of the call is in signalling mode (hangtime). With downlink
            // traffic it would wait in the queue and reach the radio out of context, so there it
            // is left out: the radio does not count traffic slots for its waiting time WT (clause
            // 23.5.1.4.8) and repeats the access once the channel is available for control.
            self.scheduler_for_mut(carrier_num)
                .dl_enqueue_grant_random_access_ack(msg_dltime.t, addr);
        };

        // tracing::debug!("rx_mac_access: {}", prim.pdu.dump_bin_full(true));
        if pdu.is_frag_start() {
            // Fragmentation start, add to defragmenter
            self.defrag.insert_first(&mut prim.pdu, msg_dltime, addr, pdu.encrypted.then_some(1));
        } else {
            // Pass directly to LLC
            if prim.pdu.get_len_remaining() == 0 {
                if pdu.reservation_req.is_some() {
                    // A radio that has more to send than fits a subslot, such as full-slot segments of
                    // the advanced link, sends only its reservation requirement (clause 23.5.2.3.1)
                    tracing::debug!("rx_mac_access: {} only asks for capacity, nothing for the LLC", addr);
                } else {
                    // Either this is a null pdu or we are at the end of the block
                    // For now, we don't deliver this. However, important data may need to be signalled upwards
                    tracing::warn!("rx_mac_access: empty PDU not passed to LLC");
                }
                return;
            };

            // Pass directly to LLC
            let sdu = {
                if prim.pdu.get_len_remaining() == 0 {
                    None // No more data in this block
                } else {
                    // TODO FIXME check if there is a reasonable way to avoid copying here by taking ownership
                    Some(BitBuffer::from_bitbuffer_pos(&prim.pdu))
                }
            };

            if sdu.is_some() {
                // We have an SDU for the LLC, deliver it.
                let m = SapMsg {
                    sap: Sap::TmaSap,
                    src: TetraEntity::Umac,
                    dest: TetraEntity::Llc,
                    msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                        carrier_num: prim.carrier_num,
                        pdu: sdu,
                        main_address: addr,
                        scrambling_code: prim.scrambling_code,
                        link_id: msg_dltime.t as u32,
                        endpoint_id: 0,        // TODO FIXME
                        new_endpoint_id: None, // TODO FIXME
                        css_endpoint_id: None, // TODO FIXME
                        air_interface_encryption: pdu.encrypted as Todo,
                        chan_change_response_req: false,
                        chan_change_handle: None,
                        chan_info: None,
                    }),
                };
                queue.push_back(m);
            } else {
                // Either this is a null pdu or we are at the end of the block
                // For now, we don't deliver this. However, important data may need to be signalled upwards
                tracing::warn!("rx_mac_data: empty PDU not passed to LLC");
            }
        }

        // Since this is not a null pdu, more MAC PDUs may follow
        // This allows parent function to continue parsing
        prim.pdu.set_raw_end(orig_end);
        prim.pdu.set_raw_pos(prim.pdu.get_raw_start() + pdu_len_bits + num_fill_bits);
        prim.pdu.set_raw_start(prim.pdu.get_raw_pos());
    }

    /// Uplink: maps an encrypted PDU's ESI back to the SSI. `None` (PDU dropped) when the PDU is
    /// encrypted but the cell runs no encryption.
    /// Tell the dashboard the first time a radio is seen sending encrypted.
    fn note_encrypting(&mut self, addr: TetraAddress, encrypted: bool) {
        if encrypted && addr.ssi_type == SsiType::Issi && self.encrypting_reported.insert(addr.ssi) {
            tracing::info!("UMAC: ISSI {} is encrypting (first encrypted PDU under the negotiated cipher key)", addr.ssi);
            // Let MM confirm a SwMI-initiated ciphering: the radio really does hold the key.
            self.config.state_write().subscribers.set_encrypting_seen(addr.ssi, true);
            if let Some(sink) = &self.telemetry {
                sink.send(TelemetryEvent::MsSecurity { issi: addr.ssi, authenticated: None, encrypting: Some(true) });
            }
        }
    }

    fn ul_resolve_esi(&self, addr: TetraAddress, encrypted: bool) -> Option<TetraAddress> {
        if !encrypted || !matches!(addr.ssi_type, SsiType::Ssi | SsiType::Issi | SsiType::Gssi) {
            return Some(addr);
        }
        let t = self.dltime.add_timeslots(-2);
        let Some(cipher) = self.ul_cipher(t) else {
            tracing::warn!("UMAC: encrypted uplink PDU from ESI {} but this cell runs no encryption; dropping", addr.ssi);
            return None;
        };
        Some(TetraAddress { ssi: cipher.ssi(addr.ssi), ..addr })
    }

    /// Whether a downlink PDU to `addr` is encrypted: non-zero marks it for the fragger, which
    /// writes the real encryption mode. Individual addresses follow the radio's registration;
    /// groups are encrypted unless configured as clear groups; the broadcast address stays clear
    /// because class 1 radios share the cell (TS 100 392-7 clause 4.2.3.1 note 3).
    fn dl_encryption_mode(&self, addr: TetraAddress) -> u8 {
        if self.dl_cipher().is_none() {
            return 0;
        }
        let encrypted = match addr.ssi_type {
            SsiType::Issi | SsiType::Ssi => self.config.state_read().subscribers.encrypted(addr.ssi).unwrap_or(false),
            SsiType::Gssi if addr.ssi == 0xFF_FFFF => false,
            SsiType::Gssi => {
                // The clear groups of the settings in use on the next downlink slot.
                if self.dl_switched() {
                    let st = self.config.state_read();
                    crate::aie::running(st.air_change.as_ref().and_then(|c| c.target.as_ref())).is_some_and(|aie| !aie.is_clear_group(addr.ssi))
                } else {
                    let cfg = self.config.config();
                    crate::aie::effective(&cfg).is_some_and(|aie| !aie.is_clear_group(addr.ssi))
                }
            }
            _ => false,
        };
        encrypted as u8
    }

    /// Where an uplink block starts in its slot's key stream (TS 100 392-7 Table 6.4): KSS(216)
    /// for the second half of a half-slot channel (STCH, SCH/HD), KSS(0) otherwise — including both
    /// SCH/HU subslots, which use KSS(0 to 91) whichever half they are in.
    /// A channel allocation sent encrypted (or clear) makes the allocated traffic timeslots carry
    /// an encrypted (or clear) call: on a class 2 cell every party of a call is in the same mode.
    fn note_traffic_encryption(&mut self, address: TetraAddress, chan_alloc: &tetra_saps::lcmc::fields::chan_alloc_req::CmceChanAllocReq, encrypted: bool) {
        if self.dl_cipher().is_none() {
            return;
        }
        let carrier = chan_alloc.carrier.unwrap_or_else(|| self.main_carrier());
        for (i, &used) in chan_alloc.timeslots.iter().enumerate() {
            if used {
                self.scheduler_for_mut(carrier).set_tch_encrypted(i as u8 + 1, encrypted);
                if encrypted { self.scheduler_for_mut(carrier).set_tch_address(i as u8 + 1, address); }
            }
        }
    }

    fn ul_kss_offset(lchan: LogicalChannel, block: PhyBlockNum) -> usize {
        match (lchan, block) {
            (LogicalChannel::Stch | LogicalChannel::SchHd, PhyBlockNum::Block2) => crate::aie::cipher::SECOND_HALF_SLOT_KSS_OFFSET,
            _ => 0,
        }
    }

    /// Decrypts the rest of an uplink block (from its position to its end) with the uplink key
    /// stream of timeslot `t`. False when the cell has no cipher.
    fn ul_decrypt(&self, pdu: &mut BitBuffer, carrier_num: u16, t: TdmaTime, kss_offset: usize, issi: u32) -> bool {
        let Some(cipher) = self.ul_cipher(t) else {
            tracing::warn!("UMAC: encrypted uplink PDU but this cell runs no encryption; dropping");
            return false;
        };
        let len = pdu.get_len_remaining();
        if kss_offset + len > crate::aie::cipher::KSS_BITS {
            tracing::warn!("UMAC: encrypted uplink PDU longer than the key stream ({} + {}); dropping", kss_offset, len);
            return false;
        }
        let Some(kss) = cipher.kss_for(carrier_num, t, true, TetraAddress::issi(issi)) else {
            tracing::warn!("UMAC: missing DCK for encrypted uplink ISSI {}; dropping", issi);
            return false;
        };
        kss.apply(pdu, pdu.get_pos(), len, kss_offset);
        true
    }

    fn rx_mac_frag_ul(&mut self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_mac_frag_ul");
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        assert!(prim.pdu.get_pos() == 0); // We should be at the start of the MAC PDU
        let carrier_num = prim.carrier_num;

        // Parse header and optional ChanAlloc
        let pdu = match MacFragUl::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacFragUl: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Strip fill bits. This message is known to fill the slot.
        let mut pdu_len_bits = prim.pdu.get_len();
        let num_fill_bits = {
            if pdu.fill_bits {
                fillbits::removal::get_num_fill_bits(&prim.pdu, pdu_len_bits, false)
            } else {
                0
            }
        };
        pdu_len_bits -= num_fill_bits;
        prim.pdu.set_raw_end(prim.pdu.get_raw_start() + pdu_len_bits);
        tracing::debug!("rx_mac_frag_ul: pdu_len_bits: {} fill_bits: {}", pdu_len_bits, num_fill_bits);

        // Get slot owner from schedule
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago. 
        let Some(slot_owner) = self.scheduler_for(carrier_num).ul_get_slot_owner(msg_dltime, prim.block_num) else {
            tracing::debug!(
                "rx_mac_frag_ul: MAC-FRAG-UL for unassigned block {:?} (start not seen — normal on RF loss)",
                prim.block_num
            );
            self.scheduler_for(carrier_num).dump_ul_schedule_full(true);
            return;
        };
        self.note_packet_channel_uplink(queue, carrier_num, msg_dltime, TetraAddress::issi(slot_owner), false);

        // Continuation of an encrypted PDU: this fragment is encrypted with its own slot's key stream.
        let encrypted = self.defrag.get_aie_info(slot_owner, msg_dltime).is_some();
        if encrypted && !self.ul_decrypt(&mut prim.pdu, carrier_num, msg_dltime, Self::ul_kss_offset(prim.logical_channel, prim.block_num), slot_owner) {
            return;
        }

        // Insert into defragmenter
        self.defrag.insert_next(&mut prim.pdu, slot_owner, msg_dltime);
    }

    fn rx_mac_end_ul(&mut self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_mac_end_ul");
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        assert!(prim.pdu.get_pos() == 0); // We should be at the start of the MAC PDU
        let carrier_num = prim.carrier_num;

        // Parse header and optional ChanAlloc
        let pdu = match MacEndUl::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacEndUl: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Will have either length_ind or reservation_req, never none or both
        let mut pdu_len_bits = if let Some(length_ind) = pdu.length_ind {
            length_ind as usize * 8
        } else {
            // No length ind, we have capacity request. Fill slot.
            prim.pdu.get_len()
        };
        if pdu_len_bits > prim.pdu.get_len() {
            tracing::debug!("truncating MAC-END-UL len from {} to {}", pdu_len_bits, prim.pdu.get_len());
            pdu_len_bits = prim.pdu.get_len();
        }

        // Strip fill bits if any
        let num_fill_bits = {
            if pdu.fill_bits {
                fillbits::removal::get_num_fill_bits(&prim.pdu, pdu_len_bits, false)
            } else {
                0
            }
        };
        pdu_len_bits -= num_fill_bits;
        let orig_end = prim.pdu.get_raw_end();
        prim.pdu.set_raw_end(prim.pdu.get_raw_start() + pdu_len_bits);
        tracing::trace!(
            "rx_mac_end_ul: pdu: {} sdu: {} fb: {}: {}",
            pdu_len_bits,
            prim.pdu.get_len_remaining(),
            num_fill_bits,
            prim.pdu.dump_bin_full(true)
        );

        // Get slot owner from schedule, decrypt if needed
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago. 
        let Some(slot_owner) = self.scheduler_for(carrier_num).ul_get_slot_owner(msg_dltime, prim.block_num) else {
            // Common with scan-list terminals that transmit on UL without waiting for a grant
            tracing::debug!("rx_mac_end_ul: Received MAC-END-UL for unassigned block {:?}", prim.block_num);
            return;
        };
        self.note_packet_channel_uplink(queue, carrier_num, msg_dltime, TetraAddress::issi(slot_owner), false);
        // Continuation of an encrypted PDU: this fragment is encrypted with its own slot's key stream.
        let encrypted = self.defrag.get_aie_info(slot_owner, msg_dltime).is_some();
        if encrypted && !self.ul_decrypt(&mut prim.pdu, carrier_num, msg_dltime, Self::ul_kss_offset(prim.logical_channel, prim.block_num), slot_owner) {
            return;
        }

        // Insert last fragment and retrieve finalized block
        let defragbuf = self.defrag.insert_last(&mut prim.pdu, slot_owner, msg_dltime);
        let Some(defragbuf) = defragbuf else {
            tracing::debug!("rx_mac_end_ul: could not obtain defragged buf (start not seen — normal on RF loss)");
            return;
        };

        // Handle reservation if present
        self.answer_reservation_requirement(carrier_num, msg_dltime, defragbuf.addr, pdu.reservation_req, false, false);

        // Pass completed block to LLC
        tracing::debug!("rx_mac_end_ul: sdu: {:?}", defragbuf.buffer.dump_bin());

        let m = SapMsg {
            sap: Sap::TmaSap,
            src: TetraEntity::Umac,
            dest: TetraEntity::Llc,
            msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                carrier_num: prim.carrier_num,
                pdu: Some(defragbuf.buffer),
                main_address: defragbuf.addr,
                scrambling_code: prim.scrambling_code,
                link_id: msg_dltime.t as u32,
                endpoint_id: 0,              // TODO FIXME
                new_endpoint_id: None,       // TODO FIXME
                css_endpoint_id: None,       // TODO FIXME
                air_interface_encryption: encrypted as Todo,
                chan_change_response_req: false,
                chan_change_handle: None,
                chan_info: None,
            }),
        };
        queue.push_back(m);

        // Since this is not a null pdu, more MAC PDUs may follow
        // This allows parent function to continue parsing
        prim.pdu.set_raw_end(orig_end);
        prim.pdu.set_raw_pos(prim.pdu.get_raw_start() + pdu_len_bits + num_fill_bits);
        prim.pdu.set_raw_start(prim.pdu.get_raw_pos());
    }

    fn rx_mac_end_hu(&mut self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_mac_end_hu");
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        assert!(prim.pdu.get_pos() == 0); // We should be at the start of the MAC PDU
        let carrier_num = prim.carrier_num;

        // Parse header and optional ChanAlloc
        let pdu = match MacEndHu::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacEndHu: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Will have either length_ind or reservation_req, never none or both
        let mut pdu_len_bits = if let Some(length_ind) = pdu.length_ind {
            if length_ind == 0 {
                // Table 21.44: length indication 0 is reserved, discard PDU
                tracing::debug!("rx_mac_end_hu: discarding PDU with reserved length indication 0");
                return;
            }
            let len = length_ind as usize * 8;
            if len > prim.pdu.get_len() { prim.pdu.get_len() } else { len }
        } else {
            // No length ind, we have capacity request. Fill slot.
            prim.pdu.get_len()
        };
        if pdu_len_bits > prim.pdu.get_len() {
            tracing::debug!("truncating MAC-END-HU len from {} to {}", pdu_len_bits, prim.pdu.get_len());
            pdu_len_bits = prim.pdu.get_len();
        }

        // Strip fill bits if any
        let num_fill_bits = {
            if pdu.fill_bits {
                fillbits::removal::get_num_fill_bits(&prim.pdu, pdu_len_bits, false)
            } else {
                0
            }
        };
        pdu_len_bits -= num_fill_bits;
        let orig_end = prim.pdu.get_raw_end();
        prim.pdu.set_raw_end(prim.pdu.get_raw_start() + pdu_len_bits);

        // set to trace
        tracing::trace!(
            "rx_mac_end_hu: pdu: {} sdu: {} fb: {}: {}",
            pdu_len_bits,
            prim.pdu.get_len_remaining(),
            num_fill_bits,
            prim.pdu.dump_bin_full(true)
        );

        // Get slot owner from schedule, decrypt if needed
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago. 
        let Some(slot_owner) = self.scheduler_for(carrier_num).ul_get_slot_owner(msg_dltime, prim.block_num) else {
            tracing::debug!(
                "rx_mac_end_hu: MAC-END-HU for unassigned block {:?} (start not seen — normal on RF loss)",
                prim.block_num
            );
            self.scheduler_for(carrier_num).dump_ul_schedule_full(true);
            return;
        };
        self.note_packet_channel_uplink(queue, carrier_num, msg_dltime, TetraAddress::issi(slot_owner), false);
        // Continuation of an encrypted PDU: this fragment is encrypted with its own subslot's key stream.
        let encrypted = self.defrag.get_aie_info(slot_owner, msg_dltime).is_some();
        if encrypted && !self.ul_decrypt(&mut prim.pdu, carrier_num, msg_dltime, Self::ul_kss_offset(prim.logical_channel, prim.block_num), slot_owner) {
            return;
        }

        // Insert last fragment and retrieve finalized block
        let defragbuf = self.defrag.insert_last(&mut prim.pdu, slot_owner, msg_dltime);
        let Some(defragbuf) = defragbuf else {
            tracing::debug!("rx_mac_end_hu: could not obtain defragged buf (start not seen — normal on RF loss)");
            return;
        };

        // Handle reservation if present
        self.answer_reservation_requirement(carrier_num, msg_dltime, defragbuf.addr, pdu.reservation_req, false, false);

        // Pass completed block to LLC
        tracing::debug!("rx_mac_end_hu: sdu: {:?}", defragbuf.buffer.dump_bin());

        let m = SapMsg {
            sap: Sap::TmaSap,
            src: TetraEntity::Umac,
            dest: TetraEntity::Llc,
            msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                carrier_num: prim.carrier_num,
                pdu: Some(defragbuf.buffer),
                main_address: defragbuf.addr,
                scrambling_code: prim.scrambling_code,
                link_id: msg_dltime.t as u32,
                endpoint_id: 0,              // TODO FIXME
                new_endpoint_id: None,       // TODO FIXME
                css_endpoint_id: None,       // TODO FIXME
                air_interface_encryption: encrypted as Todo,
                chan_change_response_req: false,
                chan_change_handle: None,
                chan_info: None,
            }),
        };
        queue.push_back(m);

        // Since this is not a null pdu, more MAC PDUs may follow
        // This allows parent function to continue parsing
        // tracing::trace!("rx_mac_end_hu: orig_end {} raw_start {} num_fill_bits {} curr_pos {}", orig_end, prim.pdu.get_raw_start(), num_fill_bits, prim.pdu.get_raw_pos());
        prim.pdu.set_raw_end(orig_end);
        prim.pdu.set_raw_pos(prim.pdu.get_raw_start() + pdu_len_bits + num_fill_bits);
        prim.pdu.set_raw_start(prim.pdu.get_raw_pos());
    }

    /// UL MAC-U-SIGNAL on STCH: extract TM-SDU and forward to LLC → MLE → CMCE.
    /// This carries signaling like U-TX CEASED / U-TX DEMAND on the traffic channel.
    fn rx_ul_mac_u_signal(&self, queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_ul_mac_u_signal");

        // Extract sdu and parse pdu
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let pdu = match MacUSignal::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacUSignal: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        if pdu.second_half_stolen {
            tracing::warn!("rx_ul_mac_u_signal: second_half_stolen not implemented");
            return;
        }

        // The remaining bits after the MAC-U-SIGNAL header are the TM-SDU (LLC PDU)
        if prim.pdu.get_len_remaining() == 0 {
            tracing::trace!("rx_ul_mac_u_signal: empty TM-SDU");
            return;
        }

        let mut sdu = BitBuffer::from_bitbuffer_pos(&prim.pdu);

        let msg_dltime = self.dltime.add_timeslots(-2);
        let key = (prim.carrier_num, msg_dltime.t);
        let owner_issi = self
            .scheduler_for(prim.carrier_num)
            .ul_get_slot_owner(msg_dltime, prim.block_num)
            .or_else(|| self.ul_signal_owner.get(&key).copied())
            .unwrap_or(0);

        let encrypted = self.scheduler_for(prim.carrier_num).tch_is_encrypted(msg_dltime.t);
        if encrypted && !self.ul_decrypt(&mut sdu, prim.carrier_num, msg_dltime,
            Self::ul_kss_offset(prim.logical_channel, prim.block_num), owner_issi) { return; }
        // Forward to LLC via TMA-SAP, same path as MAC-DATA.
        let m = SapMsg {
            sap: Sap::TmaSap,
            src: TetraEntity::Umac,
            dest: TetraEntity::Llc,
            msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                carrier_num: prim.carrier_num,
                pdu: Some(sdu),
                main_address: TetraAddress::issi(owner_issi),
                scrambling_code: prim.scrambling_code,
                link_id: msg_dltime.t as u32,
                endpoint_id: 0,
                new_endpoint_id: None,
                css_endpoint_id: None,
                air_interface_encryption: encrypted as Todo,
                chan_change_response_req: false,
                chan_change_handle: None,
                chan_info: None,
            }),
        };
        queue.push_back(m);
    }

    /// TMA-SAP MAC-U-BLCK
    fn rx_ul_mac_u_blck(&self, _queue: &mut MessageQueue, message: &mut SapMsg) {
        tracing::trace!("rx_ul_mac_u_blck");

        // Extract sdu and parse pdu
        let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let _pdu = match MacUBlck::from_bitbuf(&mut prim.pdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing MacUBlck: {:?} {}", e, prim.pdu.dump_bin());
                return;
            }
        };

        // Handle reservation if present
        // TODO implement slightly different handling since enum is not the same.
        //
        // Until reservation handling exists, do NOT panic: this handler is reachable from any
        // uplink SCH/F block a radio classifies as MAC-U-BLCK, so a bare `unimplemented!()` here
        // let a single (even conformant) uplink burst abort the whole single-threaded stack. Log
        // and drop the PDU instead, matching the sibling MAC-FRAG-UL path above.
        unimplemented_log!("rx_ul_mac_u_blck: reservation handling not implemented -- dropping MAC-U-BLCK");
    }

    fn rx_ul_tma_unitdata_req(&mut self, _queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_ul_tma_unitdata_req");

        // Extract sdu
        let SapMsgInner::TmaUnitdataReq(prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let preferred_carrier = prim.carrier_num.unwrap_or_else(|| self.main_carrier());
        let mut sdu = prim.pdu;

        // ── FACCH/Stealing path ──────────────────────────────────────────
        // stealing_permission → STCH on traffic channel for time-critical signaling
        // (D-TX CEASED, D-TX GRANTED) per EN 300 392-2, clause 23.5.
        // CRITICAL: DL STCH uses MAC-RESOURCE (124-bit half-slot), NOT MAC-U-SIGNAL (UL-only).
        if prim.stealing_permission {
            // Determine the target traffic timeslot for FACCH stealing.
            // If chan_alloc specifies a timeslot, use it; otherwise fall back to first active DL circuit.
            let traffic_ts = prim
                .chan_alloc
                .as_ref()
                .and_then(|ca| ca.timeslots.iter().enumerate().find(|&(_, &set)| set).map(|(i, _)| (i + 1) as u8))
                .or_else(|| (1..=4u8).find(|&t| self.scheduler_for(preferred_carrier).can_deliver_stealing(t)));

            if let Some(ts) = traffic_ts {
                // Guard: don't steal on a circuit that was just released (race between
                // D-RELEASE enqueue and circuit close). Drop silently — the MS will
                // receive the release via MCCH fallback or retransmit as needed.
                if !self.scheduler_for(preferred_carrier).circuit_is_active(Direction::Dl, ts) {
                    tracing::debug!(
                        "rx_ul_tma_unitdata_req: FACCH stealing on ts {} skipped (circuit already closed)",
                        ts
                    );
                    // Fall through to MCCH path so the PDU still gets delivered.
                } else {
                    // Build MAC-RESOURCE PDU for the STCH half-slot (124 type1 bits).
                    const STCH_CAP: usize = 124;

                    let has_pending_ra = self.channel_scheduler.take_pending_ra_ack(ts, prim.main_address.ssi);
                    // FACCH/STCH on an already allocated traffic slot is not a random-access
                    // response by default. Only propagate the flag when we are actually
                    // carrying a pending RA acknowledgement on this same timeslot.
                    let is_random_access_response = has_pending_ra;
                    // Encrypted like any other PDU to this address (lx-dxb): the STCH carries
                    // C-plane MAC-RESOURCE, encrypted per TS 100 392-7 clause 6.7.1.2.
                    let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(prim.main_address));
                    let mac_pdu = MacResource {
                        fill_bits: false,
                        pos_of_grant: 0,
                        encryption_mode,
                        random_access_flag: is_random_access_response,
                        length_ind: 0,
                        addr: Some(prim.main_address),
                        event_label: None,
                        // chan_alloc is only an internal timeslot-selection hint on this path.
                        usage_marker: None,
                        power_control_element: None,
                        slot_granting_element: None,
                        chan_alloc_element: None,
                    };

                    sdu.seek(0);
                    let sdu_len = sdu.get_len();
                    let hdr_len = mac_pdu.compute_header_len();

                    if encryption_mode != 0 {
                        // Built and encrypted in the slot it goes out in. It must fit one stolen
                        // slot (clause 23.4.2.1.7); otherwise it goes on the control channel.
                        let fits = Self::build_stch(mac_pdu.clone(), &mut sdu.clone(), None).is_some();
                        sdu.seek(0);
                        if fits {
                            self.channel_scheduler.dl_enqueue_stealing_ciphered(ts, mac_pdu, sdu, None, prim.tx_reporter);
                            return;
                        }
                        tracing::warn!(
                            "rx_ul_tma_unitdata_req: encrypted FACCH PDU ({} bits) for {} does not fit one stolen slot, using the MCCH",
                            sdu_len,
                            prim.main_address
                        );
                    } else if hdr_len + sdu_len <= STCH_CAP {
                        // Fits in a single stolen half-slot — one STCH block (unchanged path,
                        // used by small control PDUs and short status/SDS messages).
                        let mut mac_pdu = mac_pdu;
                        let num_fill_bits = mac_pdu.update_len_and_fill_ind(sdu_len);

                        let mut stch_block = BitBuffer::new(STCH_CAP);
                        mac_pdu.to_bitbuf(&mut stch_block);
                        sdu.seek(0);
                        stch_block.copy_bits(&mut sdu, sdu_len);
                        fillbits::addition::write(&mut stch_block, Some(num_fill_bits));

                        tracing::info!(
                            "rx_ul_tma_unitdata_req: FACCH stealing on ts {} (MAC-RESOURCE + {} SDU bits → {} STCH bits)",
                            ts,
                            sdu_len,
                            stch_block.get_len()
                        );

                        self.channel_scheduler.dl_enqueue_stealing(ts, stch_block, prim.tx_reporter);
                        return;
                    } else {
                        // Larger than one stolen half-slot: fragment across consecutive stolen
                        // half-slots (panic-safe — a fixed 124-bit buffer used to overflow here and
                        // crash the stack). Individual in-call SDS no longer reach this path: the
                        // field radios do not accept an SDS in-band on the traffic channel, so CMCE
                        // defers them to the MCCH (see sds_bs PendingSds). This path now only covers
                        // the rare oversized group/other stealing PDU. (FH-BUG-034.)
                        let mut fragger = BsFragger::new(mac_pdu, sdu, prim.tx_reporter);
                        let mut produced = 0usize;
                        loop {
                            let mut stch_block = BitBuffer::new(STCH_CAP);
                            let done = fragger.get_next_chunk(&mut stch_block);
                            self.channel_scheduler.dl_enqueue_stealing(ts, stch_block, None);
                            produced += 1;
                            if done || produced >= 32 {
                                break;
                            }
                        }
                        return;
                    }
                    // An encrypted PDU too long for one stolen slot: on to the MCCH below.
                } // end circuit_is_active guard
            } else {
                tracing::warn!("rx_ul_tma_unitdata_req: stealing requested but no active DL circuit, falling back to MCCH");
                // Fall through to normal MCCH path below
            }
        }

        // ── Normal signaling path (MCCH / SCH/F) ────────────────────────
        let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(prim.main_address));
        if let Some(chan_alloc) = &prim.chan_alloc {
            self.note_traffic_encryption(prim.main_address, chan_alloc, encryption_mode != 0);
        }
        let (usage_marker, mac_chan_alloc) = if let Some(chan_alloc) = prim.chan_alloc {
            let carrier_num = self.config.config().cell.main_carrier;
            let Some(mac_chan_alloc) = self.cmce_to_mac_chanalloc(&chan_alloc, carrier_num) else {
                if let Some(tx_reporter) = prim.tx_reporter {
                    tx_reporter.mark_discarded();
                }
                return;
            };
            (chan_alloc.usage, Some(mac_chan_alloc))
        } else {
            (None, None)
        };

        // Build MAC-RESOURCE optimistically (as if it would always fit in one slot)
        // random_access_flag: true for SSI-addressed responses to random access requests,
        // false for GSSI-addressed unsolicited group signaling. When link_id == 0,
        // there is no LLC link context, so treat the message as unsolicited too.
        let is_random_access_response = prim.main_address.ssi_type != SsiType::Gssi && prim.link_id != 0;
        let mut pdu = MacResource {
            fill_bits: false, // Updated later
            pos_of_grant: 0,
            encryption_mode,
            random_access_flag: is_random_access_response,
            length_ind: 0, // Updated later
            addr: Some(prim.main_address),
            event_label: None,
            usage_marker,
            power_control_element: None,
            slot_granting_element: None,
            chan_alloc_element: mac_chan_alloc,
        };
        pdu.update_len_and_fill_ind(sdu.get_len());

        // Let the scheduler choose MCCH versus linked signalling timeslot from
        // the LLC link context. FACCH/traffic-slot signalling uses the explicit
        // stealing path above.
        self.channel_scheduler
            .dl_enqueue_tma_for_link(prim.link_id, pdu, sdu, prim.tx_reporter);
    }

    fn rx_ul_tma_unitdata_req_carrier(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_ul_tma_unitdata_req");

        let SapMsgInner::TmaUnitdataReq(prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        // The advanced link is between one MS and the station, and never steals from speech
        if !prim.stealing_permission
            && prim.main_address.ssi_type != SsiType::Gssi
            && let Some(pdu_type) = Self::advanced_link_pdu_type(&prim.pdu)
        {
            self.send_advanced_link_pdu(prim, pdu_type);
            return;
        }
        let preferred_carrier = prim.carrier_num.unwrap_or_else(|| self.main_carrier());
        let mut sdu = prim.pdu;

        // A channel allocation for another cell (announced cell reselection type 1) names a
        // channel of that cell. It is never a hint for our own stealing timeslot.
        let cell_change = prim.chan_alloc.as_ref().is_some_and(|ca| ca.cell_change);

        if prim.stealing_permission {
            let own_alloc = prim.chan_alloc.as_ref().filter(|_| !cell_change);
            let requested_ts = prim.stealing_slot.map(|(_, ts)| ts).or_else(|| {
                own_alloc.and_then(|ca| ca.timeslots.iter().enumerate().find(|&(_, &set)| set).map(|(i, _)| (i + 1) as u8))
            });
            let requested_carrier = prim
                .stealing_slot
                .map(|(carrier, _)| carrier)
                .or_else(|| own_alloc.and_then(|ca| ca.carrier))
                .unwrap_or(preferred_carrier);
            let traffic_ts = match requested_ts {
                Some(ts) if self.scheduler_for(requested_carrier).can_deliver_stealing(ts) => Some(ts),
                // A packet data channel is always in signalling mode, there is nothing to steal from
                Some(ts) if self.scheduler_for(requested_carrier).is_pdch(ts) => None,
                Some(ts) => {
                    tracing::warn!(
                        "rx_ul_tma_unitdata_req: stealing requested for carrier={} ts {} without active DL circuit, falling back to MCCH",
                        requested_carrier,
                        ts
                    );
                    None
                }
                None => (1..=4u8).find(|&t| self.scheduler_for(requested_carrier).can_deliver_stealing(t)),
            };

            if let Some(ts) = traffic_ts {
                // A channel that is being released out of hangtime is in signalling mode (TS 100
                // 392-2 clause 19.4.4): the D-TX CEASED switched it there and nothing switched it
                // back. Stealing only exists in traffic mode (clause 19.4.3.2), so the PDU goes
                // out on the assigned channel as ordinary signalling (SCH/F). Sending it stolen
                // put one traffic mode frame on a channel whose radios were in signalling mode.
                if !cell_change && self.releasing_in_signalling_mode(requested_carrier, ts) {
                    let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(prim.main_address));
                    let mut pdu = MacResource {
                        fill_bits: false,
                        pos_of_grant: 0,
                        encryption_mode,
                        random_access_flag: false,
                        length_ind: 0,
                        addr: Some(prim.main_address),
                        event_label: None,
                        usage_marker: None,
                        power_control_element: None,
                        slot_granting_element: None,
                        chan_alloc_element: self.release_to_common_control(requested_carrier, ts, prim.main_address),
                    };
                    sdu.seek(0);
                    pdu.update_len_and_fill_ind(sdu.get_len());
                    tracing::info!(
                        "rx_ul_tma_unitdata_req: carrier={} ts {} is released in signalling mode, PDU for {} goes out as signalling",
                        requested_carrier,
                        ts,
                        prim.main_address
                    );
                    self.scheduler_for_mut(requested_carrier)
                        .dl_enqueue_tma_on_assigned_channel(ts, pdu, sdu, prim.tx_reporter);
                    return;
                }
                if self.scheduler_for(requested_carrier).circuit_is_active(Direction::Dl, ts) {
                    let has_pending_ra = self
                        .scheduler_for_mut(requested_carrier)
                        .take_pending_ra_ack(ts, prim.main_address.ssi);
                    // Only a channel allocation for another cell is sent on the STCH. Any other
                    // chan_alloc on this path is an internal hint for the stealing timeslot.
                    let (usage_marker, chan_alloc_element) = match prim.chan_alloc.as_ref().filter(|_| cell_change) {
                        Some(chan_alloc) => match Self::cell_change_chanalloc(chan_alloc) {
                            Some(element) => (chan_alloc.usage, Some(element)),
                            None => {
                                if let Some(tx_reporter) = prim.tx_reporter {
                                    tx_reporter.mark_discarded();
                                }
                                return;
                            }
                        },
                        // The D-RELEASE of a group call released while somebody talks.
                        None => (None, self.release_to_common_control(requested_carrier, ts, prim.main_address)),
                    };
                    let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(prim.main_address));
                    let mac_pdu = MacResource {
                        fill_bits: false,
                        pos_of_grant: 0,
                        encryption_mode,
                        random_access_flag: has_pending_ra,
                        length_ind: 0,
                        addr: Some(prim.main_address),
                        event_label: None,
                        usage_marker,
                        power_control_element: None,
                        slot_granting_element: None,
                        chan_alloc_element: None,
                    };

                    sdu.seek(0);
                    if encryption_mode != 0 && Self::build_stch(mac_pdu.clone(), &mut sdu.clone(), chan_alloc_element.clone()).is_some() {
                        // Built and encrypted in the slot it goes out in (lx-dxb).
                        sdu.seek(0);
                        self.scheduler_for_mut(requested_carrier)
                            .dl_enqueue_stealing_ciphered(ts, mac_pdu, sdu, chan_alloc_element, prim.tx_reporter);
                        return;
                    }
                    sdu.seek(0);
                    match Self::build_stch(mac_pdu, &mut sdu, chan_alloc_element) {
                        Some((first, None)) => {
                            self.scheduler_for_mut(requested_carrier)
                                .dl_enqueue_stealing(ts, first, prim.tx_reporter);
                            return;
                        }
                        Some((first, Some(second))) => {
                            self.scheduler_for_mut(requested_carrier)
                                .dl_enqueue_stealing_full_slot(ts, first, second, prim.tx_reporter);
                            return;
                        }
                        None if cell_change => {
                            tracing::warn!(
                                "rx_ul_tma_unitdata_req: cell change allocation for {} does not fit one stolen slot, discarding",
                                prim.main_address
                            );
                            if let Some(tx_reporter) = prim.tx_reporter {
                                tx_reporter.mark_discarded();
                            }
                            return;
                        }
                        None => {
                            // Fragmentation on the STCH is only permitted within one slot
                            // (clause 23.4.2.1.7), so a longer PDU goes on the control channel.
                            tracing::warn!(
                                "rx_ul_tma_unitdata_req: {} SDU bits for {} do not fit one stolen slot, falling back to MCCH",
                                sdu.get_len(),
                                prim.main_address
                            );
                            sdu.seek(0);
                        }
                    }
                }
            }
        }

        if cell_change {
            // A type 1 cell change is only granted to an MS on our traffic channel (clause
            // 18.3.4.7.5); without one the MLE falls back to type 2.
            tracing::warn!(
                "rx_ul_tma_unitdata_req: cell change allocation for {} without a traffic channel to steal from, discarding",
                prim.main_address
            );
            if let Some(tx_reporter) = prim.tx_reporter {
                tx_reporter.mark_discarded();
            }
            return;
        }

        let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(prim.main_address));
        let individual = prim.main_address.ssi_type != SsiType::Gssi;
        let on_pdch = individual && self.channel_scheduler.pdch_of(prim.main_address.ssi).is_some();
        let mut chan_alloc = prim.chan_alloc.filter(|ca| {
            // With stealing permission an allocation without a usage marker only names the slot to
            // steal from. It is no order to go there once nothing can be stolen.
            let names_stealing_slot = prim.stealing_permission && ca.usage.is_none();
            // SNDCP sends an MS back to common control. On common control there is nothing to leave.
            let releases = ca.alloc_type == ChanAllocType::QuitAndGo && ca.usage.is_none() && !ca.timeslots.contains(&true);
            !names_stealing_slot && !(releases && !on_pdch && prim.link_id <= 1)
        });
        // Packet data: SNDCP moves an MS to a packet data channel with an allocation that carries no
        // usage marker. Any other allocation sent to that MS (SNDCP's end-of-data QuitAndGo, or a
        // traffic channel for a call) takes it off again.
        let pdch_ts = chan_alloc.as_ref().filter(|_| individual).and_then(|ca| self.pdch_timeslot(ca));
        let mut pdch_slots = [false; 4];
        let released = chan_alloc.as_ref().is_some_and(|ca| ca.alloc_type == ChanAllocType::QuitAndGo && ca.usage.is_none());
        let leaves_pdch = pdch_ts.is_none() && chan_alloc.is_some() && individual;
        if let Some(ts) = pdch_ts {
            // If a call holds the slot, withhold the move rather than send the MS into traffic: it
            // stays where it is and asks again.
            if !self.channel_scheduler.pdch_available(ts) {
                tracing::info!(
                    "rx_ul_tma_unitdata_req: packet data channel on ts {} unavailable for {}, withholding allocation",
                    ts,
                    prim.main_address
                );
                if let Some(tx_reporter) = prim.tx_reporter {
                    tx_reporter.mark_discarded();
                }
                return;
            }
            // Calls come first on the other timeslots as well
            if let Some(chan_alloc) = &mut chan_alloc {
                for other in 1..ts {
                    chan_alloc.timeslots[other as usize - 1] &= self.channel_scheduler.pdch_available(other);
                }
                pdch_slots = chan_alloc.timeslots;
            }
        } else if let Some(chan_alloc) = &chan_alloc {
            self.note_traffic_encryption(prim.main_address, chan_alloc, encryption_mode != 0);
        }
        let (usage_marker, mac_chan_alloc) = if let Some(chan_alloc) = chan_alloc {
            let carrier_num = chan_alloc.carrier.unwrap_or(preferred_carrier);
            let Some(mac_chan_alloc) = self.cmce_to_mac_chanalloc(&chan_alloc, carrier_num) else {
                if let Some(tx_reporter) = prim.tx_reporter {
                    tx_reporter.mark_discarded();
                }
                return;
            };
            (chan_alloc.usage, Some(mac_chan_alloc))
        } else {
            (None, None)
        };

        let is_random_access_response = prim.main_address.ssi_type != SsiType::Gssi && prim.link_id != 0;
        let mut pdu = MacResource {
            fill_bits: false,
            pos_of_grant: 0,
            encryption_mode,
            random_access_flag: is_random_access_response,
            length_ind: 0,
            addr: Some(prim.main_address),
            event_label: None,
            usage_marker,
            power_control_element: None,
            slot_granting_element: None,
            chan_alloc_element: mac_chan_alloc,
        };
        pdu.update_len_and_fill_ind(sdu.get_len());

        if Self::moves_ms_awaiting_l2_ack(&pdu, &sdu) {
            // The MS acknowledges on the current channel before it moves (clause 23.5.4.3.1 b);
            // without a subslot there the acknowledgement never comes and the PDU is repeated
            // on the MCCH after the MS has left.
            if !self.channel_scheduler.ul_grant_ack_before_channel_change(prim.main_address, prim.link_id) {
                tracing::debug!("rx_ul_tma_unitdata_req: no subslot for {}'s acknowledgement before its channel change", prim.main_address);
            }
        }

        self.offer_group_call_on_packet_channels(&pdu, &sdu);

        // Normal control signalling must stay on the primary MCCH even when the
        // embedded chan_alloc points at a secondary traffic carrier. Secondary
        // BCCH carriers in `SecondaryBcchNoMcch` mode intentionally have no MCCH,
        // so enqueueing call-setup/control PDUs there makes them unschedulable
        // and drops D-CONNECT/D-SETUP for cross-carrier calls.
        self.channel_scheduler
            .dl_enqueue_tma_for_link(prim.link_id, pdu, sdu, prim.tx_reporter);

        // The allocation itself was queued on the channel the MS is on now. From here on the MS is
        // on (or off) the packet data channel, and the scheduler routes and advertises accordingly.
        if pdch_ts.is_some() {
            let turnaround = self.turnaround(prim.main_address.ssi);
            self.channel_scheduler.pdch_join_slots(pdch_slots, prim.main_address.ssi, turnaround);
        } else if released {
            self.channel_scheduler.pdch_leave(prim.main_address.ssi);
        } else if leaves_pdch {
            self.channel_scheduler.pdch_lost(prim.main_address.ssi, "allocated another channel");
            self.report_left_packet_channel(queue);
        }
    }

    /// An MS on a packet data channel does not listen to the MCCH. A PDU that sends a group to a traffic
    /// channel, the D-SETUP and its repetitions, also goes out on the packet data channels where an MS
    /// has that group attached: "a MS can be offered a group call on the PDCH and the MS may accept the
    /// group call" (TS 100 392-2 clause 28.3.4.2 e). In the hangtime of a call nobody talks, and the MS
    /// is left where it is.
    fn offer_group_call_on_packet_channels(&mut self, pdu: &MacResource, sdu: &BitBuffer) {
        let Some(group) = pdu.addr.filter(|addr| addr.ssi_type == SsiType::Gssi) else {
            return;
        };
        let Some(alloc) = pdu.chan_alloc_element.as_ref().filter(|_| pdu.usage_marker.is_some()) else {
            return;
        };
        let state = self.config.state_read();
        let mut offers: Vec<u8> = self
            .channel_scheduler
            .pdch_members()
            .filter(|&(ssi, _)| state.subscribers.is_attached_to(ssi, group.ssi))
            .map(|(_, ts)| ts)
            .collect();
        drop(state);
        offers.sort_unstable();
        offers.dedup();
        if offers.is_empty() {
            return;
        }
        let call = self.scheduler_for(alloc.carrier_num);
        if (1..=4u8).any(|ts| alloc.ts_assigned[ts as usize - 1] && call.is_hangtime(ts)) {
            return;
        }
        for ts in offers {
            tracing::info!("rx_ul_tma_unitdata_req: group call of {} is offered on the packet data channel ts {}", group.ssi, ts);
            self.channel_scheduler.pdch_enqueue_group(ts, pdu.clone(), sdu.clone());
        }
    }

    /// The type of a PDU of the advanced link, None for any other.
    fn advanced_link_pdu_type(tm_sdu: &BitBuffer) -> Option<LlcPduType> {
        tm_sdu
            .peek_bits_startoffset(0, 4)
            .and_then(|t| LlcPduType::try_from(t).ok())
            .filter(|t| {
                matches!(
                    t,
                    LlcPduType::AlSetup | LlcPduType::AlDataAlFinal | LlcPduType::AlAckAlRnr | LlcPduType::AlReconnect | LlcPduType::AlDisc
                )
            })
    }

    /// Queues a PDU of the advanced link. That link exists on the packet data channel of the MS (TS
    /// 100 392-2 clause 28.3.4.2), so a segment is only sent there; the LLC repeats it if the MS
    /// comes back. The PDUs that control the link otherwise go where the MS was last heard.
    fn send_advanced_link_pdu(&mut self, prim: TmaUnitdataReq, pdu_type: LlcPduType) {
        let addr = prim.main_address;
        if pdu_type == LlcPduType::AlDataAlFinal && self.channel_scheduler.pdch_of(addr.ssi).is_none() {
            tracing::debug!("send_advanced_link_pdu: {} is on no packet data channel, discarding a segment", addr);
            if let Some(tx_reporter) = prim.tx_reporter {
                tx_reporter.mark_discarded();
            }
            return;
        }
        let encryption_mode = prim.air_interface_encryption.map(|v| (v != 0) as u8).unwrap_or_else(|| self.dl_encryption_mode(addr));
        let mut pdu = MacResource {
            fill_bits: false,
            pos_of_grant: 0,
            encryption_mode,
            random_access_flag: false,
            length_ind: 0,
            addr: Some(addr),
            event_label: None,
            usage_marker: None,
            power_control_element: None,
            slot_granting_element: None,
            chan_alloc_element: None,
        };
        pdu.update_len_and_fill_ind(prim.pdu.get_len());
        self.channel_scheduler
            .dl_enqueue_tma_for_link(prim.link_id, pdu, prim.pdu, prim.tx_reporter);
    }

    fn rx_tma_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tma_prim");
        match message.msg {
            SapMsgInner::TmaUnitdataReq(_) => {
                self.rx_ul_tma_unitdata_req_carrier(queue, message);
            }
            _ => {
                tracing::warn!("unhandled match variant, ignoring");
            }
        }
    }

    fn rx_tlmb_prim(&mut self, _queue: &mut MessageQueue, _message: SapMsg) {
        tracing::trace!("rx_tlmb_prim");
        tracing::error!("BUG: unexpected message or state -- routing error");
        return;
    }

    /// A speech frame of the radio talking on `ts` decoded at `rssi_dbfs`. The level a radio is
    /// received at was reported to MM only from its random access, that is at the PTT press;
    /// while it talks there is none. The frames of about one second (`TALKER_RSSI_FRAMES`) are
    /// averaged and reported like a random access reading.
    fn note_talker_rssi(&mut self, queue: &mut MessageQueue, carrier_num: u16, ts: u8, rssi_dbfs: f32) {
        let key = (carrier_num, ts);
        let Some(issi) = self.scheduler_for(carrier_num).tch_speaker(ts) else {
            self.talker_rssi.remove(&key);
            return;
        };
        if !rssi_dbfs.is_finite() {
            return;
        }
        let acc = self.talker_rssi.entry(key).or_insert((issi, 0.0, 0));
        if acc.0 != issi {
            *acc = (issi, 0.0, 0);
        }
        acc.1 += rssi_dbfs as f64;
        acc.2 += 1;
        if acc.2 < TALKER_RSSI_FRAMES {
            return;
        }
        let mean = (acc.1 / acc.2 as f64) as f32;
        self.talker_rssi.remove(&key);
        queue.push_back(SapMsg {
            sap: Sap::Control,
            src: TetraEntity::Umac,
            dest: TetraEntity::Mm,
            msg: SapMsgInner::MsRssiUpdate { issi, rssi_dbfs: mean },
        });
    }

    fn rx_tmd_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tmd_prim");

        let src = message.src;
        match message.msg {
            // DL voice from Brew/upper layer → schedule for DL transmission
            SapMsgInner::TmdCircuitDataReq(prim) => {
                let carrier_num = prim.carrier_num;
                let ts = prim.ts;
                // Network/shared downlink media (Brew/TetraPack -> DL) must NOT arm the local
                // UL stuck-transmitter timer: the speaker is remote and no local radio is
                // transmitting. The timer only tracks locally-owned uplink, which is armed by
                // CallControl::FloorGranted and refreshed by TmdCircuitDataInd (real UL frames).
                if self.scheduler_for(carrier_num).circuit_is_active(Direction::Dl, ts) {
                    self.scheduler_for_mut(carrier_num).dl_schedule_tmd(ts, prim.data);
                } else {
                    tracing::warn!(
                        "rx_tmd_prim: dropping DL voice on inactive circuit carrier={} ts={} src={:?} dltime={}",
                        carrier_num,
                        ts,
                        src,
                        self.dltime
                    );
                }
            }
            // UL voice from LMAC → forward to Brew + cross-route (duplex) or loopback (simplex) to DL
            SapMsgInner::TmdCircuitDataInd(prim) => {
                let carrier_num = prim.carrier_num;
                let ts = prim.ts;
                self.note_talker_rssi(queue, carrier_num, ts, prim.rssi_dbfs);
                let mut data = prim.data;

                if self.scheduler_for(carrier_num).tch_is_encrypted(ts)
                    && self.scheduler_for(carrier_num).tch_kss(ts, self.dltime.add_timeslots(-2), true).is_none() {
                    tracing::warn!("UMAC: dropping encrypted speech without an active speaker DCK");
                    return;
                }
                // Encrypted call: undo the uplink key stream (one bit per byte, codec order).
                if (1..=4).contains(&ts)
                    && let Some(kss) = self.scheduler_for(carrier_num).tch_kss(ts, self.dltime.add_timeslots(-2), true)
                {
                    for (bit, k) in data.iter_mut().zip(kss) {
                        *bit ^= k;
                    }
                }

                // Track last UL voice frame time for inactivity detection
                if (1..=4).contains(&ts) {
                    self.last_ul_voice.insert((carrier_num, ts), self.dltime);
                    if let Some(watch) = self.hangtime_ul_watch.get_mut(&(carrier_num, ts)) {
                        watch.seen_ul = true;
                        if watch.last_reported_active != Some(true) {
                            watch.last_reported_active = Some(true);
                            queue.push_back(SapMsg {
                                sap: Sap::Control,
                                src: TetraEntity::Umac,
                                dest: TetraEntity::Cmce,
                                msg: SapMsgInner::CmceCallControl(CallControl::TrafficUlActivity {
                                    carrier_num,
                                    ts,
                                    active: true,
                                }),
                            });
                        }
                    }
                }
                if let Some(sink) = &self.telemetry {
                    sink.send(TelemetryEvent::TsVoiceActivity {
                        carrier_num,
                        ts,
                        speaker_issi: self.ul_signal_owner.get(&(carrier_num, ts)).copied(),
                    });
                }

                // Forward UL voice to the Brew slot: real Brew, LST Dispatch, or the site switch of
                // a linked multi-cell network (which copies it to the other cells).
                let brew_slot_active = self.config.config().brew.is_some()
                    || self
                        .config
                        .config()
                        .lst_dispatch
                        .as_ref()
                        .is_some_and(|c| c.enabled)
                    || self.config.config().is_site_linked();
                if brew_slot_active {
                    if self.scheduler_for(carrier_num).circuit_is_active(Direction::Ul, ts) {
                        let msg = SapMsg {
                            sap: Sap::TmdSap,
                            src: TetraEntity::Umac,
                            dest: TetraEntity::Brew,
                            msg: SapMsgInner::TmdCircuitDataInd(tetra_saps::tmd::TmdCircuitDataInd {
                                carrier_num,
                                ts,
                                data: data.clone(),
                                rssi_dbfs: f32::NEG_INFINITY,
                            }),
                        };
                        queue.push_back(msg);
                    } else {
                        tracing::trace!("rx_tmd_prim: no active UL circuit on ts={}, dropping UL voice to Brew/LST", ts);
                    }
                }

                // Forward UL voice to Asterisk if the SIP bridge is enabled. The Asterisk entity
                // keeps its own ts -> dialog map and ignores unrelated circuits, so we fan out to
                // every enabled network entity and let each self-filter by active call.
                #[cfg(feature = "asterisk")]
                if self.config.config().asterisk.enabled {
                    if self.scheduler_for(carrier_num).circuit_is_active(Direction::Ul, ts) {
                        let msg = SapMsg {
                            sap: Sap::TmdSap,
                            src: TetraEntity::Umac,
                            dest: TetraEntity::Asterisk,
                            msg: SapMsgInner::TmdCircuitDataInd(tetra_saps::tmd::TmdCircuitDataInd {
                                carrier_num,
                                ts,
                                data: data.clone(),
                                rssi_dbfs: f32::NEG_INFINITY,
                            }),
                        };
                        queue.push_back(msg);
                    } else {
                        tracing::trace!("rx_tmd_prim: no active UL circuit on ts={}, dropping UL voice to Asterisk", ts);
                    }
                }

                // Determine DL target timeslot:
                //   - Full-duplex P2P (local): UL on `ts` cross-routed to peer MS's DL on `peer_ts`.
                //   - Group / simplex (LocalLoopback, no peer_ts): same-ts loopback so all members hear.
                //   - Circuit call via Brew/TetraPack (SwMI, no peer_ts): suppress local loopback.
                //     DL audio comes from Brew via TmdCircuitDataReq; looping back UL here causes the
                //     calling MS to hear their own voice instead of the remote party.
                // Refresh the peer's UL inactivity timer so the remote MS isn't timed out while
                // only the other party is talking.
                let (dl_target_carrier, dl_target_ts) = self.scheduler_for(carrier_num).duplex_peer_route(ts).unwrap_or((carrier_num, ts));
                if self.scheduler_for(dl_target_carrier).dl_media_source(dl_target_ts) == Some(CircuitDlMediaSource::SwMI) {
                    tracing::trace!(
                        "rx_tmd_prim: circuit call carrier={} ts={}, suppressing local UL loopback (SwMI)",
                        carrier_num,
                        ts
                    );
                    return;
                }

                if self.scheduler_for(dl_target_carrier).circuit_is_active(Direction::Dl, dl_target_ts) {
                    if let Some(packed) = pack_ul_acelp_bits(&data) {
                        self.scheduler_for_mut(dl_target_carrier).dl_schedule_tmd(dl_target_ts, packed);
                    } else {
                        tracing::warn!(
                            "rx_tmd_prim: unsupported UL voice length {} on carrier={} ts={} (target carrier={} ts={}), skipping",
                            data.len(),
                            carrier_num,
                            ts,
                            dl_target_carrier,
                            dl_target_ts
                        );
                    }
                } else {
                    tracing::trace!(
                        "rx_tmd_prim: no active DL circuit on carrier={} ts={} (UL src carrier={} ts={}), skipping",
                        dl_target_carrier,
                        dl_target_ts,
                        carrier_num,
                        ts
                    );
                }
            }
            _ => {
                tracing::warn!("rx_tmd_prim: unexpected message type");
            }
        }
    }

    fn signal_lmac_second_half_stolen(&mut self, queue: &mut MessageQueue, carrier_num: u16, time: TdmaTime) {
        let m = SapMsg {
            sap: Sap::TmvSap,
            src: self.self_component,
            dest: TetraEntity::Lmac,
            msg: SapMsgInner::TmvConfigureReq(TmvConfigureReq {
                carrier_num: Some(carrier_num),
                blk2_stolen: Some(true),
                time: Some(time),
                ..Default::default()
            }),
        };
        queue.push_prio(m, MessagePrio::Immediate);
    }

    // fn rx_stch_second_half(&mut self, queue: &mut MessageQueue, message: &mut SapMsg, pending: PendingStch) {
    //     let SapMsgInner::TmvUnitdataInd(prim) = &mut message.msg else {
    //         panic!()
    //     };

    //     // Sanity checks
    //     assert!(prim.logical_channel == LogicalChannel::Stch, "rx_stch_second_half: expected STCH logical channel, got {:?}", prim.logical_channel);
    //     assert!(prim.block_num == PhyBlockNum::Block2, "rx_stch_second_half: expected Block2, got {:?}", prim.block_num);
    //     assert!(self.pending_stch.is_some(), "rx_stch_second_half: no pending STCH, cannot process second half");

    //     let mut first = pending.sdu_part;
    //     first.seek(0);
    //     let first_len = first.get_len_remaining();
    //     prim.pdu.seek(0);
    //     let second_len = prim.pdu.get_len_remaining();

    //     self.rx_mac_access(queue, message);

    //     let mut combined = BitBuffer::new(first_len + second_len);
    //     combined.copy_bits(&mut first, first_len);
    //     combined.copy_bits(&mut prim.pdu, second_len);
    //     combined.seek(0);

    //     if pending.fill_bits {
    //         let total_len = combined.get_len();
    //         let num_fill_bits = fillbits::removal::get_num_fill_bits(&combined, total_len, false);
    //         if num_fill_bits > 0 {
    //             combined.set_raw_end(total_len - num_fill_bits);
    //         }
    //         combined.seek(0);
    //     }

    //     let m = SapMsg {
    //         sap: Sap::TmaSap,
    //         src: TetraEntity::Umac,
    //         dest: TetraEntity::Llc,
    //         dltime: message.dltime,
    //         msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
    //             pdu: Some(combined),
    //             main_address: pending.addr,
    //             scrambling_code: pending.scrambling_code,
    //             endpoint_id: 0,
    //             new_endpoint_id: None,
    //             css_endpoint_id: None,
    //             air_interface_encryption: pending.encrypted as Todo,
    //             chan_change_response_req: false,
    //             chan_change_handle: None,
    //             chan_info: None,
    //         }),
    //     };
    //     queue.push_back(m);
    // }

    fn rx_control_circuit_open(&mut self, queue: &mut MessageQueue, prim: CallControl) {
        let CallControl::Open(circuit) = prim else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let ts = circuit.ts;
        let carrier_num = circuit.carrier_num;
        let dir = circuit.direction;

        // Direction::Both needs to be split into separate DL and UL operations
        // because the UMAC circuit manager tracks them independently.
        let dirs: Vec<Direction> = match dir {
            Direction::Both => vec![Direction::Dl, Direction::Ul],
            d @ (Direction::Dl | Direction::Ul) => vec![d],
            Direction::None => {
                tracing::warn!("rx_control_circuit_open: Direction::None, ignoring");
                return;
            }
        };

        for d in dirs {
            // A close deferred by the previous call on this timeslot must not reach the circuit
            // we are about to create: the tick would tear the new one down and every DL voice
            // frame after that is dropped as "inactive circuit" for the rest of the call.
            let close_was_deferred = self.cancel_pending_circuit_close(carrier_num, ts, d);

            // See if pre-existing circuit somehow needs to be closed
            if self.scheduler_for(carrier_num).circuit_is_active(d, ts) {
                if close_was_deferred {
                    // The previous call on this timeslot ended and its close was still waiting for
                    // queued FACCH/STCH to drain: the new call takes the slot over, as intended.
                    tracing::debug!(
                        "rx_control_circuit_open: replacing the ended call's circuit for {:?} carrier={} ts={}",
                        d,
                        carrier_num,
                        ts
                    );
                } else {
                    tracing::warn!(
                        "rx_control_circuit_open: Circuit already exists for {:?} carrier={} ts={}, closing first",
                        d,
                        carrier_num,
                        ts
                    );
                }
                self.scheduler_for_mut(carrier_num).close_circuit(d, ts);
            }

            let c = Circuit {
                direction: d,
                carrier_num,
                peer_carrier_num: circuit.peer_carrier_num,
                ts: circuit.ts,
                peer_ts: circuit.peer_ts,
                usage: circuit.usage,
                circuit_mode: circuit.circuit_mode,
                speech_service: circuit.speech_service,
                etee_encrypted: circuit.etee_encrypted,
                dl_media_source: circuit.dl_media_source,
            };
            self.scheduler_for_mut(carrier_num).create_circuit(d, c);
            self.announce_narrowed_packet_channels();
            self.report_left_packet_channel(queue);

            // Do NOT arm the UL inactivity (stuck-transmitter) timer merely because a
            // UL-capable circuit was opened. A UL circuit is a shared resource; opening it
            // says nothing about whether local uplink voice is expected. For locally-owned
            // calls the timer is armed by CallControl::FloorGranted and refreshed by real UL
            // frames; for SwMI network/shared calls no local radio transmits, so it must
            // stay disarmed (None) to avoid a false UlInactivityTimeout.

            tracing::debug!(
                "  rx_control_circuit_open: Setup {:?} circuit for carrier={} ts {}",
                d,
                carrier_num,
                ts
            );
        }
    }

    fn rx_control_circuit_close(&mut self, _queue: &mut MessageQueue, prim: CallControl) {
        let (dir, carrier_num, ts) = match prim {
            CallControl::Close(dir, ts) => (dir, self.main_carrier(), ts),
            CallControl::CloseSlot {
                direction,
                carrier_num,
                ts,
            } => (direction, carrier_num, ts),
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        };

        if (2..=4).contains(&ts) {
            let pending = self.pending_circuit_closes.entry((carrier_num, ts)).or_default();
            match dir {
                Direction::Both => {
                    pending.dl = true;
                    pending.ul = true;
                }
                Direction::Dl => pending.dl = true,
                Direction::Ul => pending.ul = true,
                Direction::None => {
                    tracing::warn!("rx_control_circuit_close: Direction::None, ignoring");
                    return;
                }
            }
            tracing::info!(
                "  rx_control_circuit_close: Deferred {:?} circuit close for carrier={} ts {}",
                dir,
                carrier_num,
                ts
            );
            return;
        }

        self.close_circuit_now(dir, carrier_num, ts);
    }

    /// Drop a deferred close queued for an earlier incarnation of this carrier/timeslot.
    /// Only the direction being reopened is cleared -- a close still pending for the other
    /// direction refers to a circuit nobody recreated and must still run. Returns whether a close
    /// was pending for this direction.
    fn cancel_pending_circuit_close(&mut self, carrier_num: u16, ts: u8, dir: Direction) -> bool {
        let Some(pending) = self.pending_circuit_closes.get_mut(&(carrier_num, ts)) else {
            return false;
        };
        let was_pending = match dir {
            Direction::Dl => std::mem::take(&mut pending.dl),
            Direction::Ul => std::mem::take(&mut pending.ul),
            _ => return false,
        };
        let drained = !pending.dl && !pending.ul;
        if drained {
            self.pending_circuit_closes.remove(&(carrier_num, ts));
        }
        if was_pending {
            tracing::info!(
                "  rx_control_circuit_open: Cancelled deferred {:?} circuit close for carrier={} ts {}",
                dir,
                carrier_num,
                ts
            );
        }
        was_pending
    }

    fn close_circuit_now(&mut self, dir: Direction, carrier_num: u16, ts: u8) {
        let dirs: Vec<Direction> = match dir {
            Direction::Both => vec![Direction::Dl, Direction::Ul],
            d @ (Direction::Dl | Direction::Ul) => vec![d],
            Direction::None => {
                tracing::warn!("close_circuit_now: Direction::None, ignoring");
                return;
            }
        };

        // The next call on this timeslot sets its own encryption state with its channel allocation.
        if (1..=4).contains(&ts) {
            let sched = self.scheduler_for_mut(carrier_num);
            if !sched.circuit_is_active(Direction::Dl, ts) || !sched.circuit_is_active(Direction::Ul, ts) || dir == Direction::Both {
                sched.set_tch_encrypted(ts, false);
            }
        }

        for d in dirs {
            match self.scheduler_for_mut(carrier_num).close_circuit(d, ts) {
                Some(_) => {
                    if d == Direction::Ul && (1..=4).contains(&ts) {
                        self.last_ul_voice.remove(&(carrier_num, ts));
                    }
                    tracing::info!(
                        "  rx_control_circuit_close: Closed {:?} circuit for carrier={} ts {}",
                        d,
                        carrier_num,
                        ts
                    );
                }
                None => {
                    tracing::warn!(
                        "  rx_control_circuit_close: No {:?} circuit to close for carrier={} ts {}",
                        d,
                        carrier_num,
                        ts
                    );
                }
            }
        }
    }

    /// The downlink of this traffic channel is waiting to be closed and is still in signalling
    /// mode, i.e. the call is released out of its hangtime.
    fn releasing_in_signalling_mode(&self, carrier_num: u16, ts: u8) -> bool {
        (2..=4).contains(&ts)
            && self.pending_circuit_closes.get(&(carrier_num, ts)).is_some_and(|pending| pending.dl)
            && self.scheduler_for(carrier_num).in_signalling_mode(ts)
    }

    /// Channel allocation that goes with the D-RELEASE of a group call on its traffic channel:
    /// "timeslot assigned" 0000 sends the radios to their common control channel (TS 100 392-2
    /// clauses 21.5.2 and 23.5.4.3.2). The PDU carries a TM-SDU, so the MS-MAC asks the CC,
    /// which accepts the change for a D-RELEASE (clauses 23.5.4.2.3 a) 2) and 14.5.2.3). A
    /// Motorola MTP700 that got the D-RELEASE without it showed "no service" 10 s later. The
    /// text gives no values for the other elements in this case: both directions, no monitoring
    /// pattern.
    ///
    /// A group addressed PDU for a traffic channel whose close is pending is that D-RELEASE:
    /// the CMCE closes the channel and sends nothing else on it.
    fn release_to_common_control(&self, carrier_num: u16, ts: u8, addr: TetraAddress) -> Option<ChanAllocElement> {
        let releasing = self.pending_circuit_closes.get(&(carrier_num, ts)).is_some_and(|pending| pending.dl);
        (releasing && addr.ssi_type == SsiType::Gssi).then(|| ChanAllocElement {
            alloc_type: ChanAllocType::Replace,
            ts_assigned: [false; 4],
            ul_dl_assigned: UlDlAssignment::Both,
            clch_permission: false,
            cell_change_flag: false,
            carrier_num,
            ext: None,
            mon_pattern: 0,
            frame18_mon_pattern: Some(0),
        })
    }

    fn process_pending_circuit_closes(&mut self) {
        for (carrier_num, ts) in self.pending_circuit_closes.keys().copied().collect::<Vec<_>>() {
            let pending = self.pending_circuit_closes[&(carrier_num, ts)];
            if !pending.dl && !pending.ul {
                continue;
            }

            // Signalling queued for a channel released in signalling mode (the D-RELEASE) goes
            // out before the channel is closed.
            if self.scheduler_for(carrier_num).in_signalling_mode(ts)
                && self.scheduler_for(carrier_num).has_pending_signalling(ts)
                && pending.waited < CIRCUIT_CLOSE_MAX_WAIT_TIMESLOTS
            {
                if let Some(pending) = self.pending_circuit_closes.get_mut(&(carrier_num, ts)) {
                    pending.waited += 1;
                }
                continue;
            }

            if self.scheduler_for(carrier_num).has_pending_stealing(ts) {
                tracing::debug!(
                    "process_pending_circuit_closes: waiting for FACCH/STCH drain on carrier={} ts {}",
                    carrier_num,
                    ts
                );
                continue;
            }

            self.pending_circuit_closes.remove(&(carrier_num, ts));
            if pending.dl {
                self.close_circuit_now(Direction::Dl, carrier_num, ts);
            }
            if pending.ul {
                self.close_circuit_now(Direction::Ul, carrier_num, ts);
            }
        }
    }

    /// Check for UL inactivity on traffic timeslots. If no voice frames have arrived
    /// for UL_INACTIVITY_TIMESLOTS on a timeslot with an active UL circuit (and not in
    /// hangtime), send UlInactivityTimeout to CMCE.
    fn check_ul_inactivity(&mut self, queue: &mut MessageQueue) {
        // Read from config: ul_inactivity_secs * timeslots_per_second (72 = 18 frames * 4 slots)
        // Must be above T.213 (1s) to tolerate DTX and brief RF fading.
        let ul_inactivity_timeslots: i32 = self.config.config().cell.ul_inactivity_secs as i32 * 18 * 4;

        for carrier_num in self.configured_carriers() {
            for ts in 1..=4u8 {
                let key = (carrier_num, ts);
                if !self.scheduler_for(carrier_num).circuit_is_active(Direction::Ul, ts) {
                    continue;
                }
                if self.pending_circuit_closes.get(&key).is_some_and(|pending| pending.ul) {
                    continue;
                }
                if self.scheduler_for(carrier_num).is_hangtime(ts) {
                    continue;
                }

                let timed_out = self
                    .last_ul_voice
                    .get(&key)
                    .is_some_and(|t| t.age(self.dltime) > ul_inactivity_timeslots);

                if timed_out {
                    // Not a warning here: a stray uplink frame decoded during a network talker's
                    // over ends up here too, and CMCE ignores it. CMCE warns when a local talker
                    // is really gone and it acts on it.
                    tracing::debug!(
                        "UL inactivity timeout on carrier={} ts={}, sending notification to CMCE",
                        carrier_num,
                        ts
                    );
                    self.last_ul_voice.remove(&key);

                    queue.push_back(SapMsg {
                        sap: Sap::Control,
                        src: TetraEntity::Umac,
                        dest: TetraEntity::Cmce,
                        msg: SapMsgInner::CmceCallControl(CallControl::UlInactivityTimeout { carrier_num, ts }),
                    });
                }
            }
        }
    }

    /// During hangtime watches (network hard-preempt), tell CMCE when UL has gone quiet so
    /// NetworkCallReady / talk-permit can proceed without lying about air state.
    fn check_hangtime_ul_activity(&mut self, queue: &mut MessageQueue) {
        let now = self.dltime;
        let keys: Vec<(u16, u8)> = self.hangtime_ul_watch.keys().copied().collect();
        for key in keys {
            let Some(watch) = self.hangtime_ul_watch.get(&key).copied() else {
                continue;
            };
            // Never declare quiet without having seen UL voice after FloorReleased — hangtime
            // used to drop TCH decode and that caused false quiet at ~160 ms (field log 23:19).
            let quiet = watch.seen_ul
                && self
                    .last_ul_voice
                    .get(&key)
                    .is_some_and(|t| t.age(now) >= HANGTIME_UL_QUIET_TS);
            if !quiet || watch.last_reported_active == Some(false) {
                continue;
            }
            if let Some(w) = self.hangtime_ul_watch.get_mut(&key) {
                w.last_reported_active = Some(false);
            }
            let (carrier_num, ts) = key;
            tracing::info!(
                "UMAC: hangtime UL quiet after seen voice C{}TS{} → TrafficUlActivity(false)",
                carrier_num,
                ts
            );
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Umac,
                dest: TetraEntity::Cmce,
                msg: SapMsgInner::CmceCallControl(CallControl::TrafficUlActivity {
                    carrier_num,
                    ts,
                    active: false,
                }),
            });
        }
    }

    fn rx_control(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_control");
        let SapMsgInner::CmceCallControl(prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        match prim {
            CallControl::Open(_) => {
                self.rx_control_circuit_open(queue, prim);
            }
            CallControl::Close(_, _) | CallControl::CloseSlot { .. } => {
                self.rx_control_circuit_close(queue, prim);
            }
            CallControl::SetDlMediaSource {
                carrier_num,
                ts,
                source,
            } => {
                let ok = self.scheduler_for_mut(carrier_num).set_dl_media_source(ts, source);
                if ok {
                    tracing::debug!(
                        "rx_control: SetDlMediaSource C{}TS{} -> {:?}",
                        carrier_num,
                        ts,
                        source
                    );
                }
            }
            // Floor-control signals drive traffic↔signalling transitions during hangtime.
            CallControl::FloorReleased { carrier_num, ts, .. } => {
                self.scheduler_for_mut(carrier_num).set_hangtime(ts, true);
                // Keep decoding UL as traffic so preempt quiet is based on real voice, not silence-of-decode.
                self.scheduler_for_mut(carrier_num).set_force_ul_traffic_decode(ts, true);
                // Do not clear last_ul_voice — seed watch as already active (MS was transmitting).
                if !self.last_ul_voice.contains_key(&(carrier_num, ts)) {
                    self.last_ul_voice.insert((carrier_num, ts), self.dltime);
                }
                self.ul_signal_owner.remove(&(carrier_num, ts));
                // Retain the last speaker's DCK for late voice while the preempt
                // quiet monitor is running. A new grant or call end replaces it.
                self.hangtime_ul_watch.insert(
                    (carrier_num, ts),
                    HangtimeUlWatch {
                        since: self.dltime,
                        seen_ul: true,
                        last_reported_active: Some(true),
                    },
                );
                queue.push_back(SapMsg {
                    sap: Sap::Control,
                    src: TetraEntity::Umac,
                    dest: TetraEntity::Cmce,
                    msg: SapMsgInner::CmceCallControl(CallControl::TrafficUlActivity {
                        carrier_num,
                        ts,
                        active: true,
                    }),
                });
            }
            CallControl::FloorGranted {
                carrier_num,
                ts,
                source_issi,
                ..
            } => {
                self.scheduler_for_mut(carrier_num).set_hangtime(ts, false);
                self.scheduler_for_mut(carrier_num).set_force_ul_traffic_decode(ts, false);
                self.last_ul_voice.insert((carrier_num, ts), self.dltime);
                self.ul_signal_owner.insert((carrier_num, ts), source_issi);
                self.scheduler_for_mut(carrier_num).set_tch_speaker(ts, Some(source_issi));
                self.hangtime_ul_watch.remove(&(carrier_num, ts));
            }
            CallControl::RemoteFloorGranted { carrier_num, ts, .. } => {
                self.scheduler_for_mut(carrier_num).set_hangtime(ts, false);
                self.scheduler_for_mut(carrier_num).set_force_ul_traffic_decode(ts, false);
                self.last_ul_voice.remove(&(carrier_num, ts));
                self.ul_signal_owner.remove(&(carrier_num, ts));
                self.scheduler_for_mut(carrier_num).set_tch_speaker(ts, None);
                self.hangtime_ul_watch.remove(&(carrier_num, ts));
            }
            CallControl::CallEnded { carrier_num, ts, .. } => {
                // A call released out of its hangtime keeps the channel in signalling mode until
                // the deferred close has run: the D-RELEASE still has to go out on it, and a
                // return to traffic mode needs a CC message (TS 100 392-2 clause 19.4.4). Closing
                // the circuit ends the hangtime.
                if !self.releasing_in_signalling_mode(carrier_num, ts) {
                    self.scheduler_for_mut(carrier_num).set_hangtime(ts, false);
                }
                self.scheduler_for_mut(carrier_num).set_force_ul_traffic_decode(ts, false);
                self.last_ul_voice.remove(&(carrier_num, ts));
                self.ul_signal_owner.remove(&(carrier_num, ts));
                self.scheduler_for_mut(carrier_num).set_tch_speaker(ts, None);
                self.hangtime_ul_watch.remove(&(carrier_num, ts));
            }

            // UlInactivityTimeout / TrafficUlActivity (UMAC) and TalkerLeftCell (Brew) go to CMCE only
            CallControl::UlInactivityTimeout { .. } | CallControl::TalkerLeftCell { .. } | CallControl::TrafficUlActivity { .. } => {}

            // NetworkCall* and NetworkCircuit* are for CMCE ↔ Brew, not UMAC
            CallControl::NetworkCallStart { .. }
            | CallControl::NetworkCallReady { .. }
            | CallControl::NetworkCallEnd { .. }
            | CallControl::NetworkCallHold { .. }
            | CallControl::GroupListenersAvailable { .. }
            | CallControl::OngoingGroupCall { .. }
            | CallControl::NetworkCallMediaActivity { .. }
            | CallControl::NetworkCircuitSetupRequest { .. }
            | CallControl::NetworkCircuitSetupAccept { .. }
            | CallControl::NetworkCircuitSetupReject { .. }
            | CallControl::NetworkCircuitAlert { .. }
            | CallControl::NetworkCircuitConnectRequest { .. }
            | CallControl::NetworkCircuitConnectConfirm { .. }
            | CallControl::NetworkCircuitSimplexGranted { .. }
            | CallControl::NetworkCircuitSimplexIdle { .. }
            | CallControl::NetworkCircuitMediaReady { .. }
            | CallControl::NetworkCircuitDtmf { .. }
            | CallControl::NetworkCircuitRelease { .. }
            | CallControl::SiteCallPriority { .. }
            | CallControl::EmergencyEnded { .. }
            | CallControl::GroupCallReleased { .. }
            | CallControl::SiteHandoverPrepare { .. }
            | CallControl::SiteForwardRegistration { .. }
            | CallControl::SiteForwardRegistrationResult { .. }
            | CallControl::HandoverRequest { .. }
            | CallControl::HandoverResult { .. }
            | CallControl::HandoverDone { .. }
            | CallControl::HandoverFailed { .. }
            | CallControl::ReselectionAnnounced { .. }
            | CallControl::HandoverPrepareGroupCall { .. }
            | CallControl::HandoverGroupCallReady { .. }
            | CallControl::SiteHandoverIndividualCall { .. }
            | CallControl::IndividualCallRestoreRequest { .. }
            | CallControl::IndividualCallRestoreAnswer { .. }
            | CallControl::IndividualCallHandoffRequest { .. }
            | CallControl::IndividualCallHandoffAnswer { .. }
            | CallControl::RegisteredWithoutCall { .. }
            | CallControl::SiteAreaMembers { .. }
            | CallControl::SitePresenceProbe { .. } => {
                tracing::trace!("rx_control: ignoring CMCE-Brew notification (not for UMAC)");
            }
        }
    }
}

impl TetraEntityTrait for UmacBs {
    fn entity(&self) -> TetraEntity {
        TetraEntity::Umac
    }

    fn set_config(&mut self, config: SharedConfig) {
        self.control_snapshots_enabled = config.config().telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
        self.control_snapshot_last_emit = None;
        self.config = config;
    }

    fn rx_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        // tracing::debug!("rx_prim: {:?}", message);
        // tracing::debug!(ts=%message.dltime, "rx_prim: {:?}", message);

        match message.sap {
            Sap::TmvSap => {
                self.rx_tmv_prim(queue, message);
            }
            Sap::TmaSap => {
                self.rx_tma_prim(queue, message);
            }
            Sap::TmdSap => {
                self.rx_tmd_prim(queue, message);
            }
            Sap::TlmbSap => {
                self.rx_tlmb_prim(queue, message);
            }
            Sap::TlmcSap => {
                unimplemented_log!("rx_prim: TLMC SAP not implemented -- dropping message");
            }
            Sap::Control => {
                self.rx_control(queue, message);
            }
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        }
    }

    fn tick_start(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        self.dltime = ts;
        self.refresh_config();
        self.follow_air_change();
        self.refresh_system_wide_services();

        // Expire stale uplink reassembly contexts. Without this the defrag map only ever
        // grows: entries are added per uplink SSI on a fragmentation start and removed only
        // by a matching MAC-END, which an MS (or an attacker) is free to never send.
        self.defrag.age_buffers(ts);

        if self.channel_scheduler.cur_dltime != ts && self.channel_scheduler.cur_dltime == (TdmaTime { t: 0, f: 0, m: 0, h: 0 }) {
            // Upon start of the system, we need to set the dl time for the channel scheduler
            self.channel_scheduler.set_dl_time(ts);
            for scheduler in &mut self.secondary_channel_schedulers {
                scheduler.set_dl_time(ts);
            }
        } else {
            // When running, we adopt the new time and check for desync
            self.channel_scheduler.tick_start(ts);
            for scheduler in &mut self.secondary_channel_schedulers {
                scheduler.tick_start(ts);
            }
        }

        // Check for UL inactivity (stuck transmitter detection)
        self.check_ul_inactivity(queue);
        // While hangtime is held after FloorReleased, report UL quiet to CMCE for preempt Ready.
        self.check_hangtime_ul_activity(queue);

        // Feed the health monitor's Congestion domain: current downlink scheduling backlog.
        if crate::cell_context::is_primary() {
            crate::health::registry().set_dl_queue_depth(self.channel_scheduler.dl_queue_depth());
        }

        // Collect/construct traffic that should be sent down to the LMAC
        // This is basically the _previous_ timeslot
        let mut slots = Vec::with_capacity(1 + self.secondary_channel_schedulers.len());
        slots.push(self.channel_scheduler.finalize_ts_for_tick());
        self.report_left_packet_channel(queue);
        self.publish_packet_channel_widths();
        for scheduler in &mut self.secondary_channel_schedulers {
            if let Some(slot) = scheduler.finalize_secondary_ts_for_tick() {
                slots.push(slot);
            }
        }
        let s = SapMsg {
            sap: Sap::TmvSap,
            src: self.self_component,
            dest: TetraEntity::Lmac,
            msg: SapMsgInner::TmvUnitdataReqSlots(TmvUnitdataReqSlots { slots }),
        };
        tracing::trace!("UmacBs tick: Pushing finalized timeslot to LMAC: {:?}", s);
        queue.push_back(s);

        self.process_pending_circuit_closes();
        self.publish_control_snapshot(Instant::now());
    }
}

/// Pack UL ACELP voice bits (274 bits, one-bit-per-byte) into packed byte array for DL transmission.
/// Handles both already-packed (35 bytes) and unpacked (274 bytes) formats.
fn pack_ul_acelp_bits(bits: &[u8]) -> Option<Vec<u8>> {
    const PACKED_TCH_S_BYTES: usize = (TCH_S_CAP + 7) / 8;

    // Already packed format — pass through
    if bits.len() == PACKED_TCH_S_BYTES {
        return Some(bits.to_vec());
    }
    // Insufficient data
    if bits.len() < TCH_S_CAP {
        return None;
    }

    // Pack 274 one-bit-per-byte into 35 bytes (last byte has 2 padding bits)
    let mut out = Vec::with_capacity(PACKED_TCH_S_BYTES);
    for chunk_idx in 0..PACKED_TCH_S_BYTES {
        let mut byte = 0u8;
        for bit in 0..8 {
            let bit_idx = chunk_idx * 8 + bit;
            if bit_idx < TCH_S_CAP {
                byte |= (bits[bit_idx] & 1) << (7 - bit);
            }
        }
        out.push(byte);
    }
    Some(out)
}

#[cfg(test)]
mod live_carrier_tests {
    use super::*;

    /// A live carrier change: the secondary carrier's scheduler sends on the new number, the main
    /// carrier comes with the rebuilt broadcast PDUs.
    #[test]
    fn the_secondary_scheduler_follows_a_live_carrier_change() {
        let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        let dual = |cfg: &mut tetra_config::bluestation::StackConfig, main: u16| {
            cfg.cell.main_carrier = main;
            cfg.cell.secondary_carrier = Some(main + 1);
            let carriers = cfg.bs_phase_mod_carriers().unwrap();
            let s = cfg.phy_io.soapysdr.as_mut().unwrap();
            s.fs = Some(1_000_000.0);
            s.dl_freq = carriers[0].1 as f64;
            s.ul_freq = carriers[0].2 as f64;
            s.tx_center_freq = Some((carriers[0].1 as f64 + carriers[1].1 as f64) / 2.0);
            s.rx_center_freq = Some((carriers[0].2 as f64 + carriers[1].2 as f64) / 2.0);
        };
        let main = cfg.cell.main_carrier;
        dual(&mut cfg, main);
        let shared = SharedConfig::from_parts(cfg.clone(), None);
        let mut umac = UmacBs::new(shared.clone(), None);
        dual(&mut cfg, main + 4);
        shared.replace_config(cfg.clone()).unwrap();
        umac.refresh_config();
        assert_eq!(umac.secondary_channel_schedulers[0].carrier_num(), cfg.cell.main_carrier + 1);
        assert_eq!(umac.main_carrier(), cfg.cell.main_carrier);
    }

    /// An announced security change: the downlink switches on its slot, the uplink two slots
    /// later (EN 300 392-7 clause 4.5.5.4); the commit replaces the plan with the config.
    #[test]
    fn an_announced_security_change_switches_the_uplink_two_slots_after_the_downlink() {
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        assert!(crate::aie::effective(&cfg).is_none(), "example config runs class 1");
        let shared = SharedConfig::from_parts(cfg.clone(), None);
        let mut umac = UmacBs::new(shared.clone(), None);
        let aie = tetra_config::bluestation::CfgAie {
            class3: None, enabled: true, ksg: 1, sckn: 2, sck: tetra_config::bluestation::CipherKey([5; 10]), sck_vn: 6, clear_groups: Vec::new(),
        };
        let at = TdmaTime { t: 1, f: 1, m: 20, h: 3 };
        shared.state_write().air_change = Some(tetra_config::bluestation::AirChange { target: Some(aie.clone()), lead_secs: 5, at: Some(at) });
        umac.dltime = at.add_timeslots(-100);
        umac.follow_air_change();
        assert!(umac.ul_cipher(at.add_timeslots(1)).is_none(), "uplink still class 1 on the slot after the switch");
        assert!(umac.ul_cipher(at.add_timeslots(2)).is_some(), "uplink class 2 two slots after");
        assert!(umac.dl_cipher().is_none());
        umac.dltime = at.add_timeslots(-(crate::umac::subcomp::bs_sched::MACSCHED_TX_AHEAD as i32));
        assert!(umac.dl_cipher().is_some(), "the downlink slot built next is the announced one");

        let mut committed = cfg;
        committed.security.aie = Some(aie);
        shared.state_write().air_change = None;
        shared.replace_config(committed).unwrap();
        umac.refresh_config();
        umac.follow_air_change();
        assert!(umac.next_air.is_none() && umac.cipher.is_some());
    }
}

#[cfg(test)]
#[path = "control_snapshot_tests.rs"]
mod control_snapshot_tests;
