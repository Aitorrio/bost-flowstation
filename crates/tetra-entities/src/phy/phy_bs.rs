use crossbeam_channel::Sender;

use tetra_config::bluestation::SharedConfig;
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, BurstType, PhyBlockNum, PhyBlockType, Sap, TdmaTime, TrainingSequence, unimplemented_log};
use tetra_pdus::phy::traits::rxtx_dev::RxBurstBits;
use tetra_pdus::phy::traits::rxtx_dev::{RxTxDev, TxSlotBits};
use tetra_saps::tp::TpUnitdataInd;
use tetra_saps::{SapMsg, SapMsgInner};

use crate::phy::components::phy_io_file::{FileWriteMsg, PhyIoFileMode};
use crate::phy::components::{burst_consts::*, slotter, train_consts::*};
use crate::umac::subcomp::bs_sched::MACSCHED_TX_AHEAD;
use crate::{MessageQueue, TetraEntityTrait};

use super::components::phy_io_file::PhyIoFile;

pub struct PhyBs<D: RxTxDev> {
    config: SharedConfig,
    dltime: TdmaTime,

    /// Channel for asynchronous downlink TX data logging
    dl_tx_sender: Option<Sender<FileWriteMsg>>,
    /// Channel for asynchronous uplink RX data logging
    ul_rx_sender: Option<Sender<FileWriteMsg>>,

    /// Testing mode: Transmit input data from file instead of from stack
    dl_input_file: Option<PhyIoFile>,
    /// Testing mode: Parse input data from file instead of from SDR
    ul_input_file: Option<PhyIoFile>,

    /// RX/TX device
    rxtxdev: D,

    tick: u64,
    rx_generation: Option<u64>,

    /// Next time a device/file error may be logged at warn level. These fire per
    /// timeslot (~70/s), so an unfiltered warning would bury the journal.
    err_log_next: std::time::Instant,
}

/// Minimum interval between warnings about a failing timeslot.
const ERR_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// True if a recurring error may be logged at warn level now. Callers log at debug
/// otherwise, so nothing is lost when tracing is turned up. Takes the deadline by
/// reference rather than &mut self so it can be called while the RX/TX device is borrowed.
fn may_warn(next: &mut std::time::Instant) -> bool {
    let now = std::time::Instant::now();
    if now >= *next {
        *next = now + ERR_LOG_INTERVAL;
        true
    } else {
        false
    }
}

pub(super) fn publish_rx_reference(cell: u8, sdr: Option<&tetra_config::bluestation::CfgSoapySdr>) {
    tetra_core::rx_level::set_rx_ref(cell, rx_ref(sdr));
    tetra_core::rx_level::set_rx_desc(cell, rx_desc(sdr));
}

/// What stands for the receive settings of a cell's SDR for the RX alignment table: the uplink
/// frequency, the device, the receive antenna, the receive gains and the sample rate.
fn rx_ref(sdr: Option<&tetra_config::bluestation::CfgSoapySdr>) -> u32 {
    let Some(s) = sdr else {
        return 0;
    };
    let mut gains: Vec<String> = s.rx_gains.iter().map(|(k, v)| format!("{k}={v}")).collect();
    gains.sort();
    let mut parts = vec![
        format!("{}", s.ul_freq),
        format!("{:?}", s.rx_center_freq),
        format!("{:?}", s.device),
        format!("{:?}", s.rx_ant),
        format!("{:?}", s.fs),
        format!("{:?}", s.rx_ch),
    ];
    parts.extend(gains);
    tetra_core::rx_level::rx_ref_of(&parts)
}

/// The same settings in words, for the operator of the RX alignment (`tetra_core::rx_level`).
fn rx_desc(sdr: Option<&tetra_config::bluestation::CfgSoapySdr>) -> String {
    let Some(s) = sdr else {
        return String::new();
    };
    let mut gains: Vec<String> = s.rx_gains.iter().map(|(k, v)| format!("{k} {v} dB")).collect();
    gains.sort();
    let mut parts = vec![format!("uplink {:.4} MHz", s.ul_freq / 1e6)];
    if !gains.is_empty() {
        parts.push(format!("RX gain {}", gains.join(" / ")));
    }
    if let Some(a) = &s.rx_ant {
        parts.push(format!("antenna {a}"));
    }
    if let Some(fs) = s.fs {
        parts.push(format!("sample rate {:.0} kHz", fs / 1e3));
    }
    if let Some(d) = &s.device {
        parts.push(format!("device {d}"));
    }
    parts.join(" · ")
}

impl<D: RxTxDev> PhyBs<D> {
    pub fn new(config: SharedConfig, rxtxdev: D) -> Self {
        let c = &config.config().phy_io;

        let dl_tx_logger = c
            .dl_tx_file
            .as_ref()
            .and_then(|f| PhyIoFile::create_async_writer(f, "dl_tx_logger".to_string()).ok());
        let ul_rx_logger = c
            .ul_rx_file
            .as_ref()
            .and_then(|f| PhyIoFile::create_async_writer(f, "ul_rx_logger".to_string()).ok());

        let dl_input_file = if let Some(ref f) = c.dl_input_file {
            Some(PhyIoFile::new(f, PhyIoFileMode::ReadRepeat).expect("Failed to open dl_input_file"))
        } else {
            None
        };
        let ul_input_file = if let Some(ref f) = c.ul_input_file {
            Some(PhyIoFile::new(f, PhyIoFileMode::Read).expect("Failed to open ul_input_file"))
        } else {
            None
        };

        Self {
            config,
            dltime: TdmaTime::default(),
            dl_tx_sender: dl_tx_logger,
            ul_rx_sender: ul_rx_logger,
            dl_input_file,
            ul_input_file,
            rxtxdev,
            tick: 0,
            rx_generation: None,
            err_log_next: std::time::Instant::now(),
        }
    }

    fn send_rxblock_to_lmac(
        queue: &mut MessageQueue,
        carrier_num: u16,
        train_type: TrainingSequence,
        burst_type: BurstType,
        block_type: PhyBlockType,
        block_num: PhyBlockNum,
        bits: BitBuffer,
        rssi_dbfs: f32,
    ) {
        let sapmsg = SapMsg {
            sap: Sap::TpSap,
            src: TetraEntity::Phy,
            dest: TetraEntity::Lmac,
            msg: SapMsgInner::TpUnitdataInd(TpUnitdataInd {
                carrier_num,
                train_type,
                burst_type,
                block_type,
                block_num,
                block: bits,
                rssi_dbfs,
            }),
        };
        queue.push_back(sapmsg);
    }

    fn split_rxslot_and_send_to_lmac(queue: &mut MessageQueue, carrier_num: u16, burst: &RxBurstBits<'_>) {
        let train_seq = burst.train_type;
        match train_seq {
            TrainingSequence::NormalTrainSeq1 => {
                if burst.bits.len() != NUB_BITS {
                    tracing::warn!("PHY: NUB burst wrong length ({} != {}), dropping", burst.bits.len(), NUB_BITS);
                    return;
                }

                let mut blk = BitBuffer::new(NUB_BLK_BITS * 2);
                blk.copy_bits_from_bitarr(&burst.bits[NUB_BLK1_OFFSET..NUB_BLK1_OFFSET + NUB_BLK_BITS]);
                blk.copy_bits_from_bitarr(&burst.bits[NUB_BLK2_OFFSET..NUB_BLK2_OFFSET + NUB_BLK_BITS]);
                blk.seek(0);

                Self::send_rxblock_to_lmac(
                    queue,
                    carrier_num,
                    train_seq,
                    BurstType::NUB,
                    PhyBlockType::NUB,
                    PhyBlockNum::Both,
                    blk,
                    burst.rssi_dbfs,
                );
            }
            TrainingSequence::NormalTrainSeq2 => {
                if burst.bits.len() != NUB_BITS {
                    tracing::warn!("PHY: NUB burst wrong length ({} != {}), dropping", burst.bits.len(), NUB_BITS);
                    return;
                }

                let blk1 = BitBuffer::from_bitarr(&burst.bits[NUB_BLK1_OFFSET..NUB_BLK1_OFFSET + NUB_BLK_BITS]);
                let blk2 = BitBuffer::from_bitarr(&burst.bits[NUB_BLK2_OFFSET..NUB_BLK2_OFFSET + NUB_BLK_BITS]);

                Self::send_rxblock_to_lmac(
                    queue,
                    carrier_num,
                    train_seq,
                    BurstType::NUB,
                    PhyBlockType::NUB,
                    PhyBlockNum::Block1,
                    blk1,
                    burst.rssi_dbfs,
                );
                Self::send_rxblock_to_lmac(
                    queue,
                    carrier_num,
                    train_seq,
                    BurstType::NUB,
                    PhyBlockType::NUB,
                    PhyBlockNum::Block2,
                    blk2,
                    burst.rssi_dbfs,
                );
            }
            TrainingSequence::ExtendedTrainSeq => {
                if burst.bits.len() != CUB_BITS {
                    tracing::warn!("PHY: CUB burst wrong length ({} != {}), dropping", burst.bits.len(), CUB_BITS);
                    return;
                }

                let mut blk = BitBuffer::new(CUB_BLK_BITS * 2);
                blk.copy_bits_from_bitarr(&burst.bits[CUB_BLK1_OFFSET..CUB_BLK1_OFFSET + CUB_BLK_BITS]);
                blk.copy_bits_from_bitarr(&burst.bits[CUB_BLK2_OFFSET..CUB_BLK2_OFFSET + CUB_BLK_BITS]);
                blk.seek(0);

                Self::send_rxblock_to_lmac(
                    queue,
                    carrier_num,
                    train_seq,
                    BurstType::CUB,
                    PhyBlockType::SSN1,
                    PhyBlockNum::Block1,
                    blk,
                    burst.rssi_dbfs,
                );
            }
            other => {
                tracing::debug!("PHY: training sequence {:?} not handled in split_rxslot, dropping", other);
            }
        }
    }

    fn build_dl_burst(&mut self, prim: tetra_saps::tp::TpUnitdataReqSlot) -> Option<[u8; TIMESLOT_TYPE4_BITS]> {
        let mut dl_burst = [0u8; TIMESLOT_TYPE4_BITS];
        if let Some(dl_input_file) = &mut self.dl_input_file {
            if let Err(e) = dl_input_file.read_block(&mut dl_burst) {
                // Replay is a testing mode; a bad input file must not take the cell down.
                if may_warn(&mut self.err_log_next) {
                    tracing::warn!("PHY: failed to read dl_input_file ({:?}), dropping burst", e);
                } else {
                    tracing::debug!("PHY: failed to read dl_input_file ({:?}), dropping burst", e);
                }
                return None;
            }
            return Some(dl_burst);
        }

        let mut bbk = [0u8; 30];
        prim.bbk.expect("TP slot missing BBK").to_bitarr(&mut bbk);

        Some(match prim.burst_type {
            BurstType::SDB => {
                assert!(prim.train_type == TrainingSequence::SyncTrainSeq);
                assert!(prim.blk1.is_some() && prim.blk2.is_some());

                let mut blk1 = [0u8; 120];
                let mut blk2 = [0u8; 216];
                prim.blk1.expect("SDB missing blk1").to_bitarr(&mut blk1);
                prim.blk2.expect("SDB missing blk2").to_bitarr(&mut blk2);
                slotter::build_sdb(&blk1, &bbk, &blk2)
            }
            BurstType::NDB => {
                let mut blk1 = [0u8; 216];
                let mut blk2 = [0u8; 216];

                match prim.train_type {
                    TrainingSequence::NormalTrainSeq1 => {
                        assert!(prim.blk1.is_some() && prim.blk2.is_none());
                        let mut blk1_src = prim.blk1.expect("NDB missing blk1");
                        blk1_src.to_bitarr(&mut blk1);
                        blk1_src.to_bitarr(&mut blk2);
                    }
                    TrainingSequence::NormalTrainSeq2 => {
                        assert!(prim.blk1.is_some() && prim.blk2.is_some());
                        prim.blk1.expect("NDB missing blk1").to_bitarr(&mut blk1);
                        prim.blk2.expect("NDB missing blk2").to_bitarr(&mut blk2);
                    }
                    other => {
                        tracing::warn!("PHY: unsupported training sequence {:?} for NDB burst, dropping", other);
                        return None;
                    }
                }

                slotter::build_ndb(prim.train_type, &blk1, &bbk, &blk2)
            }
            other => {
                tracing::warn!("PHY: unsupported burst type {:?}, dropping", other);
                return None;
            }
        })
    }

    fn rx_tpsap_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        self.tick += 1;

        let prims = match message.msg {
            SapMsgInner::TpUnitdataReq(prim) => vec![prim],
            SapMsgInner::TpUnitdataReqSlots(batch) => batch.slots,
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        };

        let mut dl_bursts = Vec::with_capacity(prims.len());
        let mut carrier_nums = Vec::with_capacity(prims.len());
        for prim in prims {
            let carrier_num = prim.carrier_num;
            if let Some(burst) = self.build_dl_burst(prim) {
                carrier_nums.push(carrier_num);
                dl_bursts.push(burst);
            }
        }

        let tx_time = self.dltime.add_timeslots(MACSCHED_TX_AHEAD as i32);
        let tx_slots = dl_bursts
            .iter()
            .zip(carrier_nums.iter())
            .map(|(burst, carrier_num)| TxSlotBits {
                carrier_num: *carrier_num,
                time: tx_time,
                slot: Some(burst),
                ..Default::default()
            })
            .collect::<Vec<_>>();

        if let Some(dl_tx_sender) = &self.dl_tx_sender {
            for burst in &dl_bursts {
                let _ = dl_tx_sender.try_send(FileWriteMsg::WriteBlock(burst.to_vec()));
            }
        }

        // Refresh on the first slot and on reload, before the driver can report
        // any settings it had to retain after a failed live change.
        let generation = self.config.config_generation();
        let c = self.config.config();
        if self.rx_generation != Some(generation) {
            publish_rx_reference(c.cell_id.0, c.phy_io.soapysdr.as_ref());
            self.rx_generation = Some(generation);
        }
        let (rxl_cell, main_carrier) = (c.cell_id.0, c.cell.main_carrier);

        // A failed timeslot must never unwind: everything runs on one thread with no
        // catch_unwind, so a panic here kills the whole cell and systemd crash-loops it.
        // An RX overflow on a loaded RPi + LimeSDR is an everyday event -- drop this
        // timeslot's RX and let the next tick resync. TX has already been queued above.
        let rx = match self.rxtxdev.rxtx_timeslot(&tx_slots) {
            Ok(rx) => rx,
            Err(e) => {
                if may_warn(&mut self.err_log_next) {
                    tracing::warn!(ts=%self.dltime, "rxtx_timeslot failed ({:?}), skipping this timeslot", e);
                } else {
                    tracing::debug!(ts=%self.dltime, "rxtx_timeslot failed ({:?}), skipping this timeslot", e);
                }
                return;
            }
        };

        // The uplink slot just received: its level on the main carrier is what the cell receives
        // right now, for the RX alignment (`tetra_core::rx_level`).
        for rx_slot in rx {
            if let Some(rx_slot) = rx_slot {
                if rx_slot.carrier_num == main_carrier {
                    tetra_core::rx_level::note_slot(rxl_cell, rx_slot.slot.rssi_dbfs);
                }
                let mut slot_sent = false;
                if rx_slot.slot.train_type != TrainingSequence::NotFound {
                    tracing::debug!(ts=%self.dltime, carrier=rx_slot.carrier_num, "rx_tpsap_prim got {:?} in fullslot", rx_slot.slot.train_type);

                    if let Some(ul_rx_sender) = &self.ul_rx_sender {
                        let _ = ul_rx_sender.try_send(FileWriteMsg::WriteHeaderAndBlock(3, self.tick, rx_slot.slot.bits.to_vec()));
                    }

                    Self::split_rxslot_and_send_to_lmac(queue, rx_slot.carrier_num, &rx_slot.slot);
                    slot_sent = true;
                }
                if rx_slot.subslot1.train_type != TrainingSequence::NotFound {
                    tracing::debug!(ts=%self.dltime, carrier=rx_slot.carrier_num, "rx_tpsap_prim got {:?} in subslot1", rx_slot.subslot1.train_type);
                    if slot_sent {
                        tracing::debug!("Multiple candidate bursts detected in one slot; forwarding all (LMAC CRC drops false positives)");
                    }
                    if let Some(ul_rx_sender) = &self.ul_rx_sender {
                        let _ = ul_rx_sender.try_send(FileWriteMsg::WriteHeaderAndBlock(1, self.tick, rx_slot.subslot1.bits.to_vec()));
                    }

                    Self::split_rxslot_and_send_to_lmac(queue, rx_slot.carrier_num, &rx_slot.subslot1);
                    slot_sent = true;
                }
                if rx_slot.subslot2.train_type != TrainingSequence::NotFound {
                    tracing::debug!(ts=%self.dltime, carrier=rx_slot.carrier_num, "rx_tpsap_prim got {:?} in subslot2", rx_slot.subslot2.train_type);
                    if slot_sent {
                        tracing::debug!("Multiple candidate bursts detected in one slot; forwarding all (LMAC CRC drops false positives)");
                    }
                    if let Some(ul_rx_sender) = &self.ul_rx_sender {
                        let _ = ul_rx_sender.try_send(FileWriteMsg::WriteHeaderAndBlock(2, self.tick, rx_slot.subslot2.bits.to_vec()));
                    }

                    Self::split_rxslot_and_send_to_lmac(queue, rx_slot.carrier_num, &rx_slot.subslot2);
                }
            }
        }
    }

    fn rx_tpc_prim(&mut self, _queue: &mut MessageQueue, _message: SapMsg) {
        unimplemented_log!("rx_tpc_prim: TPC SAP not implemented");
    }
}

impl<D: RxTxDev + Send + 'static> TetraEntityTrait for PhyBs<D> {
    fn entity(&self) -> TetraEntity {
        TetraEntity::Phy
    }

    fn rx_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::debug!("rx_prim: {:?}", message);

        match message.sap {
            Sap::TpSap => {
                self.rx_tpsap_prim(queue, message);
            }
            Sap::TpcSap => {
                self.rx_tpc_prim(queue, message);
            }
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
            }
        }
    }

    fn tick_start(&mut self, _queue: &mut MessageQueue, ts: TdmaTime) {
        self.dltime = ts;
        let _ = &self.config;
        let _ = &self.ul_input_file;
    }
}

#[cfg(test)]
mod tests {
    use super::rx_ref;
    use std::collections::HashMap;
    use tetra_config::bluestation::CfgSoapySdr;

    fn sdr() -> CfgSoapySdr {
        CfgSoapySdr {
            ul_freq: 433_200_000.0,
            dl_freq: 438_200_000.0,
            rx_center_freq: None,
            tx_center_freq: None,
            ppm_err: 0.0,
            device: Some("plutosdr".into()),
            rx_ant: None,
            tx_ant: None,
            rx_gains: HashMap::from([("PGA".to_string(), 40.0), ("LNA".to_string(), 10.0)]),
            tx_gains: HashMap::from([("PGA".to_string(), 80.0)]),
            fs: None,
            rx_ch: None,
            tx_ch: None,
            tx_dc_offset: (0.0, 0.0),
            etsi_tx_measurement: false,
        }
    }

    /// A measuring table stops applying when this number changes: it follows what the received
    /// level depends on, and nothing else.
    #[test]
    fn rx_ref_follows_the_receive_settings_only() {
        let base = rx_ref(Some(&sdr()));
        assert_ne!(base, 0);
        assert_eq!(base, rx_ref(Some(&sdr())), "the same settings, the same number (gain order does not matter)");
        let mut s = sdr();
        s.rx_gains.insert("PGA".into(), 45.0);
        assert_ne!(rx_ref(Some(&s)), base, "another receive gain");
        let mut s = sdr();
        s.ul_freq += 25_000.0;
        assert_ne!(rx_ref(Some(&s)), base, "another uplink frequency");
        let mut s = sdr();
        s.rx_ant = Some("RX2".into());
        assert_ne!(rx_ref(Some(&s)), base, "another receive antenna");
        let mut s = sdr();
        s.tx_gains.insert("PGA".into(), 60.0);
        s.dl_freq += 25_000.0;
        s.tx_ant = Some("TX1".into());
        assert_eq!(rx_ref(Some(&s)), base, "transmit settings do not count");
        assert_eq!(rx_ref(None), 0, "no SDR configured");
    }
}
