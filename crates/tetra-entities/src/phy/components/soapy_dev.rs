//! Resampling, buffering and timestamp handling
//! between SDR device and modulator/demodulator code.

use rustfft;
use tetra_config::bluestation::{SharedConfig, StackConfig, sec_phy_soapy::CfgSoapySdr};

use tetra_pdus::phy::traits::rxtx_dev::RxSlotBits;
use tetra_pdus::phy::traits::rxtx_dev::RxTxDev;
use tetra_pdus::phy::traits::rxtx_dev::RxTxDevError;
use tetra_pdus::phy::traits::rxtx_dev::TxSlotBits;

use crate::net_telemetry::channel::TelemetrySink;
use crate::net_telemetry::events::TelemetryEvent;
use crate::phy::components::soapy_dev;

use super::calibration::{self, CalControl, CalEngine, PhyDevice};
use super::tx_vector_error;
use super::demodulator;
use super::dsp_types::*;
use super::fcfb;
use super::modulator;
use super::soapyio;

pub struct SdrConfig<'a> {
    /// SoapySDR device arguments
    pub dev_args: &'a [(&'a str, &'a str)],
    /// SDR RX center frequency
    pub rx_freq: Option<f64>,
    /// SDR TX center frequency
    pub tx_freq: Option<f64>,
}

#[derive(Default)]
pub struct PhyConfig<'a> {
    /// Downlink/uplink carrier frequency pairs to monitor.
    /// Uplink frequency can be set to None to monitor downlink only.
    pub monitor_frequencies: &'a [(f64, Option<f64>)],
    /// Carrier numbers corresponding to `monitor_frequencies`, if any.
    pub monitor_carrier_numbers: &'a [u16],
    /// Downlink carrier frequencies for a BS.
    pub bs_dl_frequencies: &'a [f64],
    /// Uplink carrier frequencies for a BS.
    pub bs_ul_frequencies: &'a [f64],
    /// Carrier numbers corresponding to BS uplink/downlink frequencies.
    pub bs_carrier_numbers: &'a [u16],
}

/// Use one readback for passband validation, channelization and the TX monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Centers {
    rx: f64,
    tx: f64,
}

impl Centers {
    fn read(sdr: &soapyio::SoapyIo) -> Result<Self, String> {
        Ok(Self {
            rx: if sdr.rx_enabled() { sdr.rx_center_frequency().map_err(|e| format!("read RX center: {e}"))? } else { 0.0 },
            tx: if sdr.tx_enabled() { sdr.tx_center_frequency().map_err(|e| format!("read TX center: {e}"))? } else { 0.0 },
        })
    }

    fn checked(self, phy: &PhyConfig, rx_fs: f64, tx_fs: f64) -> Result<Self, String> {
        if !StackConfig::carriers_fit(self.rx, rx_fs, phy.bs_ul_frequencies) {
            return Err("SDR readback does not cover all uplink channels".into());
        }
        if !StackConfig::carriers_fit(self.tx, tx_fs, phy.bs_dl_frequencies) {
            return Err("SDR readback does not cover all downlink channels".into());
        }
        Ok(self)
    }
}

pub struct RxTxDevSoapySdr {
    /// Released for OTA or if a failed live retune cannot be rolled back.
    sdr: Option<soapyio::SoapyIo>,
    rx_dsp: Option<RxDsp>,
    tx_dsp: Option<TxDsp>,
    health: Option<SdrHealthMonitor>,
    /// RX gain calibration engine, driven one PHY tick at a time.
    cal: CalEngine,
    /// Shared slot the dashboard posts calibration/gain/register actions to and reads results
    /// from. On the primary cell this is the process-global handle; on extra cells it is an
    /// unshared dead handle (see [`calibration::claim_phy_control`]).
    cal_control: CalControl,
    /// Timeslots the uplink demodulators skipped over lost samples and the stack has not yet
    /// ticked through. Each pending one makes `rxtx_timeslot` return an empty slot without
    /// waiting for RX, so the stack's clock catches up with the air again.
    pending_skipped_slots: u32,
    /// Rate limit for the stack catch-up warning.
    catch_up_log_next: std::time::Instant,
    /// Follows gains, antennas and ppm of the cell's config at run time.
    live: LiveSdr,
}

/// What [`RxTxDevSoapySdr::follow_config`] needs to apply a live configuration change.
struct LiveSdr {
    cfg: SharedConfig,
    generation: u64,
    /// The SDR settings in effect.
    applied: CfgSoapySdr,
    centers: Centers,
    /// Carriers of the other cells on a shared SDR (see `with_shared_carriers`).
    extra_carriers: Vec<(u16, u32, u32)>,
    /// This cell's carriers (number, DL Hz, UL Hz) the SDR is tuned for.
    carriers: Vec<(u16, u32, u32)>,
    telemetry: Option<TelemetrySink>,
}

/// Carrier numbers and their ppm-corrected downlink and uplink frequencies, this cell's first,
/// then `extra_carriers`.
fn carrier_frequencies(config: &StackConfig, soapy_cfg: &CfgSoapySdr, extra_carriers: &[(u16, u32, u32)]) -> (Vec<u16>, Vec<f64>, Vec<f64>) {
    let mut bs_carriers = config.bs_phase_mod_carriers().expect("validated carrier configuration should compute");
    bs_carriers.extend_from_slice(extra_carriers);
    // PPM-correct the per-carrier frequencies fed to the DSP channelizer, exactly as the SDR
    // centre frequency is corrected before tuning (soapyio.rs). This is essential, not cosmetic:
    // the FCFB places each carrier at bin offset `carrier - centre`, and `centre` is read back
    // from the (already ppm-corrected) hardware LO. If the carriers stayed uncorrected the bin
    // offset would absorb an equal-and-opposite `-err`, cancelling the LO correction so the net
    // emitted/received RF never moved — the "changing ppm_err does nothing" bug. Correcting the
    // carriers too makes net RF = carrier·(1+ppm/1e6), the intended calibration, and is robust to
    // LO tuning quantisation since `centre` is the actual readback.
    (
        bs_carriers.iter().map(|(c, _, _)| *c).collect(),
        bs_carriers.iter().map(|(_, dl_hz, _)| soapy_cfg.correct_frequency(*dl_hz as f64).0).collect(),
        bs_carriers.iter().map(|(_, _, ul_hz)| soapy_cfg.correct_frequency(*ul_hz as f64).0).collect(),
    )
}

/// The gains and antennas that differ between two SDR settings (live configuration). A gain is
/// set when its value changed; a gain or antenna that was removed is left as it is (the reload
/// restarts for that, see `config_reload`).
#[derive(Debug, Default, PartialEq)]
struct SdrChanges {
    rx_gains: Vec<(String, f64)>,
    tx_gains: Vec<(String, f64)>,
    rx_ant: Option<String>,
    tx_ant: Option<String>,
    retune: bool,
}

fn sdr_changes(old: &CfgSoapySdr, new: &CfgSoapySdr) -> SdrChanges {
    let changed = |o: &std::collections::HashMap<String, f64>, n: &std::collections::HashMap<String, f64>| {
        let mut v: Vec<(String, f64)> = n.iter().filter(|(k, db)| o.get(*k) != Some(db)).map(|(k, db)| (k.clone(), *db)).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    SdrChanges {
        rx_gains: changed(&old.rx_gains, &new.rx_gains),
        tx_gains: changed(&old.tx_gains, &new.tx_gains),
        rx_ant: new.rx_ant.clone().filter(|a| old.rx_ant.as_ref() != Some(a)),
        tx_ant: new.tx_ant.clone().filter(|a| old.tx_ant.as_ref() != Some(a)),
        retune: old.ppm_err != new.ppm_err
            || old.effective_rx_center_freq_corrected().0 != new.effective_rx_center_freq_corrected().0
            || old.effective_tx_center_freq_corrected().0 != new.effective_tx_center_freq_corrected().0,
    }
}

/// Rate-limit helper for the catch-up warning: true at most once every 5 s.
fn may_warn_catch_up(next: &mut std::time::Instant) -> bool {
    let now = std::time::Instant::now();
    if now >= *next {
        *next = now + std::time::Duration::from_secs(5);
        true
    } else {
        false
    }
}

type FftPlanner = rustfft::FftPlanner<RealSample>;

/// Open the SDR, retrying briefly before giving up.
///
/// A *software* restart (e.g. the dashboard "Restart" button, which exits the process so systemd
/// restarts it) can momentarily leave the USB SDR still held / mid-re-enumeration when the new
/// process comes up, so the first open right after the old process exits often fails. Panicking on
/// that first failure turned an ordinary restart into a systemd crash-loop ("web restart causes
/// infinite crash loop"): every retry hit the same not-yet-released device. Retrying in-process
/// lets the radio settle within this one process instead of bouncing the whole service. A genuinely
/// absent or misconfigured radio still aborts after the window (and the unit's StartLimit then caps
/// the systemd-level retries so it can't loop forever).
/// Open the SDR with a short retry window. Returns `Err` instead of panicking so the
/// process (and dashboard) can stay up in degraded / setup mode when no radio is present.
fn open_sdr_with_retry(cfg: &SharedConfig) -> Result<soapyio::SoapyIo, String> {
    const ATTEMPTS: u32 = 6;
    const DELAY: std::time::Duration = std::time::Duration::from_secs(5);
    let mut last_err = String::from("unknown SDR open error");
    for attempt in 1..=ATTEMPTS {
        match soapyio::SoapyIo::new(cfg) {
            Ok(sdr) => return Ok(sdr),
            Err(e) if attempt < ATTEMPTS => {
                last_err = e.to_string();
                tracing::warn!(
                    "Failed to open SDR device (attempt {}/{}): {}. Retrying in {}s \
                     (device may still be releasing after a restart)...",
                    attempt,
                    ATTEMPTS,
                    e,
                    DELAY.as_secs()
                );
                std::thread::sleep(DELAY);
            }
            Err(e) => {
                last_err = e.to_string();
                tracing::error!(
                    "Failed to open SDR device after {} attempts: {}. Check that the SDR is plugged \
                     in, not held by another process (SoapySDRUtil/GQRX/another bluestation-bs), and \
                     that the device driver in [phy_io.soapysdr] matches the hardware. Continuing \
                     without RF so the dashboard / setup wizard remain available.",
                    ATTEMPTS,
                    e
                );
            }
        }
    }
    Err(format!(
        "Failed to open SDR device after {ATTEMPTS} attempts: {last_err}"
    ))
}

impl RxTxDevSoapySdr {
    pub fn new(cfg: &SharedConfig) -> Result<Self, String> {
        Self::with_telemetry(cfg, None)
    }

    /// Construct with an attached telemetry sink so the TX DSP can stream
    /// live spectrum + constellation snapshots to the dashboard.
    ///
    /// Returns `Err` when the SDR cannot be opened so callers can degrade instead of aborting.
    pub fn with_telemetry(cfg: &SharedConfig, telemetry: Option<TelemetrySink>) -> Result<Self, String> {
        Self::with_shared_carriers(cfg, telemetry, &[])
    }

    /// Like [`Self::with_telemetry`] for an SDR shared by several cells: `extra_carriers` are the
    /// (carrier, DL Hz, UL Hz) of the other cells, appended after this cell's own so the device's
    /// modulators and demodulators cover every carrier. Gains, antennas and ppm come from `cfg`.
    pub fn with_shared_carriers(
        cfg: &SharedConfig,
        telemetry: Option<TelemetrySink>,
        extra_carriers: &[(u16, u32, u32)],
    ) -> Result<Self, String> {
        let mut fft_planner = rustfft::FftPlanner::new();

        // TODO FIXME currently no MS and MON support in the below statement; need to fix
        let generation = cfg.config_generation();
        let config_guard = cfg.config();
        let soapy_cfg = config_guard
            .as_ref()
            .phy_io
            .soapysdr
            .as_ref()
            .ok_or_else(|| "Soapysdr config must be set for Soapysdr PhyIo".to_string())?;

        let (dl_corrected, dl_err) = soapy_cfg.dl_freq_corrected();
        let (ul_corrected, ul_err) = soapy_cfg.ul_freq_corrected();

        tracing::info!(
            "Freqs: DL / UL: {:.6} MHz / {:.6} MHz   PPM: {:.2} -> err {:.0} / {:.0} hz, adj {:.6} MHz / {:.6} MHz",
            soapy_cfg.dl_freq / 1e6,
            soapy_cfg.ul_freq / 1e6,
            soapy_cfg.ppm_err,
            dl_err,
            ul_err,
            dl_corrected / 1e6,
            ul_corrected / 1e6
        );

        // A later ppm change retunes and rebuilds the channelizer live (`follow_config`).
        let (bs_carrier_numbers, bs_dl_frequencies, bs_ul_frequencies) =
            carrier_frequencies(&config_guard, soapy_cfg, extra_carriers);
        let tx_dc_offset = soapy_cfg.tx_dc_offset;
        let etsi_tx_measurement = soapy_cfg.etsi_tx_measurement;
        let applied = soapy_cfg.clone();
        let carriers = config_guard.bs_phase_mod_carriers().unwrap_or_default();
        let phy_config = soapy_dev::PhyConfig {
            monitor_frequencies: &[],
            monitor_carrier_numbers: &[],
            bs_dl_frequencies: &bs_dl_frequencies,
            bs_ul_frequencies: &bs_ul_frequencies,
            bs_carrier_numbers: &bs_carrier_numbers,
        };

        // Drop the config read-lock before opening the SDR (SoapyIo also reads SharedConfig).
        drop(config_guard);

        // Retry the open briefly rather than aborting the process — a software restart
        // can leave the USB SDR held for a moment, and a missing radio must not kill the dashboard.
        let sdr = open_sdr_with_retry(cfg)?;
        let centers = Centers::read(&sdr)?.checked(&phy_config, sdr.rx_sample_rate(), sdr.tx_sample_rate())?;
        let live = LiveSdr {
            cfg: cfg.clone(),
            generation,
            applied,
            centers,
            extra_carriers: extra_carriers.to_vec(),
            carriers,
            telemetry: telemetry.clone(),
        };

        let health_telemetry = telemetry.clone();

        // Claim the shared calibration control (primary cell) or a dead one (extra cells), and
        // publish the device's register-interface names once so the dashboard editor can offer
        // them. Reading them here is a one-off init read, safely on the constructing thread.
        let cal_control = calibration::claim_phy_control();
        {
            let ifaces = sdr.list_sx_register_ifaces();
            if let Ok(mut c) = cal_control.lock() {
                if c.register_ifaces.is_empty() {
                    c.register_ifaces = ifaces;
                }
            }
        }

        Ok(Self {
            rx_dsp: if sdr.rx_enabled() {
                Some(RxDsp::new(&mut fft_planner, sdr.rx_sample_rate(), centers.rx, &phy_config))
            } else {
                None
            },

            tx_dsp: if sdr.tx_enabled() {
                let mut tx = TxDsp::new(&mut fft_planner, sdr.tx_sample_rate(), centers.tx, &phy_config, telemetry, etsi_tx_measurement);
                tx.set_dc_offset(tx_dc_offset);
                if tx_dc_offset != (0.0, 0.0) {
                    tracing::info!("PHY: TX DC offset I {:+.5} Q {:+.5}", tx_dc_offset.0, tx_dc_offset.1);
                }
                Some(tx)
            } else {
                None
            },

            health: health_telemetry.map(SdrHealthMonitor::new),
            cal: CalEngine::new(),
            cal_control,
            pending_skipped_slots: 0,
            catch_up_log_next: std::time::Instant::now(),
            live,

            sdr: Some(sdr),
        })
    }

    /// Live configuration: apply changed gains and antennas to the running SDR, and a changed ppm
    /// correction by retuning and rebuilding the channelizer for the corrected carrier
    /// frequencies. The sample and block counters carry over, so the stack's timing does not
    /// move; at most one block of a slot is lost. Runs on the PHY thread, between slots.
    fn follow_config(&mut self) {
        let generation = self.live.cfg.config_generation();
        if generation == self.live.generation {
            return;
        }
        self.live.generation = generation;
        let config = self.live.cfg.config();
        let Some(new) = config.phy_io.soapysdr.as_ref() else { return };
        let Some(sdr) = self.sdr.as_mut() else { return };
        let old = &self.live.applied;
        let changes = sdr_changes(old, new);
        let carriers = config.bs_phase_mod_carriers().unwrap_or_default();
        let moved = carriers != self.live.carriers;
        if moved && (!self.live.extra_carriers.is_empty() || carriers.len() != self.live.carriers.len()) {
            tracing::warn!("PHY: carrier change on a shared SDR or with another number of carriers requires a restart");
            crate::phy::phy_bs::publish_rx_reference(config.cell_id.0, Some(old));
            return;
        }
        if changes.retune || moved {
            let (numbers, dl, ul) = carrier_frequencies(&config, new, &self.live.extra_carriers);
            let phy_config = PhyConfig {
                bs_dl_frequencies: &dl,
                bs_ul_frequencies: &ul,
                bs_carrier_numbers: &numbers,
                ..Default::default()
            };
            let rx_fs = sdr.rx_sample_rate();
            let tx_fs = sdr.tx_sample_rate();
            let result = sdr.retune(new, config.stack_mode)
                .and_then(|_| Centers::read(sdr))
                .and_then(|c| c.checked(&phy_config, rx_fs, tx_fs));
            let centers = match result {
                Ok(c) => c,
                Err(error) => {
                    // RX may have moved before TX failed. Keep the old DSP only
                    // if the driver confirms both of its original LO frequencies.
                    let restored = sdr.retune(old, config.stack_mode).and_then(|_| Centers::read(sdr));
                    if restored == Ok(self.live.centers) {
                        tracing::warn!("PHY: retune failed ({error}), restored the previous frequencies");
                        crate::phy::phy_bs::publish_rx_reference(config.cell_id.0, Some(old));
                    } else {
                        tracing::error!("PHY: retune failed ({error}) and the old frequencies could not be verified: {restored:?}");
                        self.rx_dsp = None;
                        self.tx_dsp = None;
                        self.health = None;
                        drop(self.sdr.take());
                        crate::rf_status::set_error("SoapySDR", "RF off after failed retune and rollback. Check settings and restart.");
                        crate::phy::phy_bs::publish_rx_reference(config.cell_id.0, None);
                    }
                    return;
                }
            };
            let mut planner = FftPlanner::new();
            if let Some(old_rx) = self.rx_dsp.take() {
                let mut rx = RxDsp::new(&mut planner, rx_fs, centers.rx, &phy_config);
                rx.continue_from(old_rx);
                self.rx_dsp = Some(rx);
            }
            if let Some(old_tx) = self.tx_dsp.take() {
                let mut tx = TxDsp::new(&mut planner, tx_fs, centers.tx, &phy_config, self.live.telemetry.clone(), new.etsi_tx_measurement);
                tx.continue_from(old_tx);
                self.tx_dsp = Some(tx);
            }
            self.live.centers = centers;
            self.live.carriers = carriers;
            tracing::info!("PHY: retuned live (ppm {} -> {})", old.ppm_err, new.ppm_err);
        }
        if old.tx_dc_offset != new.tx_dc_offset
            && let Some(tx) = self.tx_dsp.as_mut()
        {
            tx.set_dc_offset(new.tx_dc_offset);
            tracing::info!("PHY: TX DC offset I {:+.5} Q {:+.5} (live configuration)", new.tx_dc_offset.0, new.tx_dc_offset.1);
        }
        if old.etsi_tx_measurement != new.etsi_tx_measurement
            && let Some(monitor) = self.tx_dsp.as_mut().and_then(|tx| tx.monitor.as_mut())
        {
            monitor.set_etsi(new.etsi_tx_measurement);
            tracing::info!("PHY: ETSI TX measurement {} (live configuration)", if new.etsi_tx_measurement { "on" } else { "off" });
        }
        let mut applied = new.clone();
        for (rx, gains) in [(true, &changes.rx_gains), (false, &changes.tx_gains)] {
            for (name, db) in gains {
                // TOML parsing lowercases the keys. Use the same element names
                // as the supported drivers use when the device is opened.
                let element = name.to_ascii_uppercase();
                let result = if rx { sdr.set_rx_gain(&element, *db) } else { sdr.set_tx_gain(&element, *db) };
                if let Err(e) = result {
                    tracing::warn!("PHY: live configuration: {e}");
                    let (before, after) = if rx { (&old.rx_gains, &mut applied.rx_gains) } else { (&old.tx_gains, &mut applied.tx_gains) };
                    if let Some(previous) = before.get(name) {
                        after.insert(name.clone(), *previous);
                    } else {
                        after.remove(name);
                    }
                } else {
                    tracing::info!("PHY: {} gain {element} = {db} dB (live configuration)", if rx { "RX" } else { "TX" });
                }
            }
        }
        for (rx, ant) in [(true, &changes.rx_ant), (false, &changes.tx_ant)] {
            if let Some(ant) = ant {
                if let Err(e) = sdr.set_antenna(rx, ant) {
                    tracing::warn!("PHY: live configuration: {e}");
                    if rx {
                        applied.rx_ant.clone_from(&old.rx_ant);
                    } else {
                        applied.tx_ant.clone_from(&old.tx_ant);
                    }
                } else {
                    tracing::info!("PHY: {} antenna {ant} (live configuration)", if rx { "RX" } else { "TX" });
                }
            }
        }
        if (!changes.rx_gains.is_empty() || !changes.tx_gains.is_empty())
            && let Some(health) = self.health.as_mut()
        {
            health.forget_gains();
        }
        if applied.rx_gains != new.rx_gains || applied.rx_ant != new.rx_ant {
            crate::phy::phy_bs::publish_rx_reference(config.cell_id.0, Some(&applied));
        }
        self.live.applied = applied;
    }

    /// Drop Soapy streams/device so the cell leaves the air (OTA compile path).
    fn power_off_for_ota(&mut self) {
        if self.sdr.is_none() {
            return;
        }
        tracing::warn!("PHY: shutting down SDR for OTA update");
        self.rx_dsp = None;
        self.tx_dsp = None;
        self.health = None;
        drop(self.sdr.take());
        crate::rf_status::set_offline("RF off for OTA update");
    }

    /// Process a block of received signal.
    /// Return true if processing can be continued,
    /// false if a slot has been demodulated and rxtx_timeslot should return.
    fn process_rx_block(&mut self) -> Result<bool, RxTxDevError> {
        let Some(sdr) = self.sdr.as_mut() else {
            return Ok(false);
        };
        if let Some(rx_dsp) = &mut self.rx_dsp {
            rx_dsp.process_block(sdr)
        } else {
            Ok(false)
        }
    }

    /// Consume one buffered air slot, accounting for any real gaps in its samples.
    /// Used for ordinary delivery and for a TX catch-up tick: advancing only the
    /// stack while leaving the RX slot buffered permanently shifts every later
    /// uplink indication (including the MCCH reservation) into the wrong TDMA slot.
    fn receive_air_slot(&mut self, tx_slot: &[TxSlotBits]) -> Result<(), RxTxDevError> {
        while self.process_rx_block()? {
            while self.process_tx_block(tx_slot)? {}
        }
        if let Some(rx_dsp) = &mut self.rx_dsp {
            let skipped = rx_dsp.take_skipped_slots();
            if skipped > 0 {
                tracing::warn!("RX skipped {} slot(s) over lost samples, advancing the stack to match", skipped);
                self.pending_skipped_slots += skipped;
            }
        }
        Ok(())
    }

    /// Produce a block of transmit signal.
    /// Return true if processing can be continued,
    /// false if more data is needed
    /// or if it wants to wait before producing more.
    fn process_tx_block(&mut self, tx_slot: &[TxSlotBits]) -> Result<bool, RxTxDevError> {
        let Some(sdr) = self.sdr.as_mut() else {
            return Ok(false);
        };
        if let Some(tx_dsp) = &mut self.tx_dsp {
            if sdr.tx_possible() {
                tx_dsp.process_block(sdr, self.rx_dsp.as_ref().map(|rx_dsp| rx_dsp.rx_block_count), tx_slot)
            } else {
                Ok(false)
            }
        } else {
            Ok(false)
        }
    }
}

impl RxTxDev for RxTxDevSoapySdr {
    fn rxtx_timeslot<'a>(
        &'a mut self,
        tx_slot: &[TxSlotBits],
        // TODO multiple demodulators
    ) -> Result<Vec<Option<RxSlotBits<'a>>>, RxTxDevError> {
        if crate::rf_status::ota_rf_off_requested() {
            self.power_off_for_ota();
        }
        self.follow_config();
        if self.sdr.is_none() {
            // Pace ~1 TDMA slot so the stack does not busy-spin while cargo builds.
            std::thread::sleep(std::time::Duration::from_millis(57));
            return Ok(Vec::new());
        }

        // First generate as much TX signal as possible at the moment.
        while self.process_tx_block(tx_slot)? {}

        // The stack advances one timeslot per call, and the LMAC labels every uplink burst from
        // the stack's clock (dltime - 2). So the stack and the uplink demodulators must always
        // advance together: a tick without an RX slot on one side only is an off-by-one that
        // mislabels every uplink burst from then on (voice lands on a slot with no circuit, the
        // UL inactivity timer fires 3 s into every call, SDS from radios is never reassembled).
        //
        // 1. Lost RX samples made the uplink demodulators skip slots on their own: tick the
        //    stack through them without waiting for RX, otherwise its clock stays behind the
        //    air for good and every TX block from then on is "too late" (the cell goes silent).
        if self.pending_skipped_slots > 0 {
            self.pending_skipped_slots -= 1;
            return Ok(Vec::new());
        }

        // 2. A TX deadline was missed without an RX sample gap. The stream can still
        //    contain the corresponding old RX slot. Consume and discard that air slot
        //    before the stack advances; returning empty without consuming it shifts all
        //    subsequent uplink indications by one slot. Do not artificially advance the
        //    demodulator's sample counter: real lost samples are accounted for separately.
        if let (Some(tx_dsp), Some(sdr)) = (self.tx_dsp.as_ref(), self.sdr.as_ref()) {
            let behind = tx_dsp.stack_slots_behind(sdr, tx_slot)?;
            if behind > 0 {
                if may_warn_catch_up(&mut self.catch_up_log_next) {
                    tracing::warn!(
                        "Stack is {} slot(s) behind the SDR clock, consuming buffered RX while ticking forward",
                        behind
                    );
                }
                self.receive_air_slot(tx_slot)?;
                if let Some(rx_dsp) = &mut self.rx_dsp {
                    // This slot belongs to the catch-up tick, never to the next tick.
                    drop(rx_dsp.take_slot_bits());
                }
                return Ok(Vec::new());
            }
        }

        self.receive_air_slot(tx_slot)?;

        // SDR health: temperature readback, throttled to once every ~10 s.
        // Done here (not on a separate thread) so we can borrow &self.sdr safely
        // without locking. Only the temperature is read live now; gains are cached after
        // the first read because they never change and the USB readback was stalling the
        // PHY thread (FH-BUG-023). The single remaining sensor read is cheap and rare.
        if let (Some(health), Some(sdr)) = (self.health.as_mut(), self.sdr.as_ref()) {
            health.tick(sdr);
        }

        // RX gain calibration: one step per tick, measuring the block the demod just read.
        // Distinct fields (sdr / rx_dsp / cal / cal_control) so the disjoint borrows are fine.
        // The engine is idle (a cheap `try_lock` only) unless the dashboard asked for a sweep,
        // a live gain apply, or a register read/write.
        if let Some(sdr) = self.sdr.as_mut() {
            let measurement = self.rx_dsp.as_ref().and_then(|rx| rx.measure_last_block());
            self.cal.tick(sdr, measurement, &self.cal_control);
        }

        if let Some(rx_dsp) = &mut self.rx_dsp {
            Ok(rx_dsp.take_slot_bits())
        } else {
            Ok(Default::default())
        }
    }
}

struct RxDsp {
    rx_fcfb: fcfb::AnalysisInputProcessor,

    rx_block_size: fcfb::InputBlockSize,
    rx_buffer: Vec<ComplexSample>,
    /// How much of rx_buffer has been filled
    rx_buffer_i: usize,
    rx_block_count: fcfb::BlockCount,

    monitors: Vec<MonitorDlUlPair>,
    ul_demodulators: Vec<DemodulatorChannel>,
}

impl RxDsp {
    fn new(fft_planner: &mut FftPlanner, sdr_sample_rate: f64, center_frequency: f64, phy_config: &PhyConfig) -> Self {
        let rx_fcfb_params = fcfb::AnalysisInputParameters {
            // Use a bin spacing of 500 Hz.
            // This is a submultiple of the 72 kHz modem sample rate
            // and allows tuning in steps of 500 Hz.
            fft_size: (sdr_sample_rate / 500.0).round() as usize,
            center_frequency,
            sample_rate: sdr_sample_rate,
            overlap: fcfb::Overlap::O1_4,
        };

        let fcfb = fcfb::AnalysisInputProcessor::new(fft_planner, rx_fcfb_params);
        let rx_block_size = fcfb.input_block_size();

        Self {
            rx_block_size,
            rx_buffer: vec![num::zero(); rx_block_size.overlap + rx_block_size.new],
            rx_buffer_i: 0,
            rx_fcfb: fcfb,
            rx_block_count: 0,

            monitors: phy_config
                .monitor_frequencies
                .iter()
                .enumerate()
                .map(|(i, (dl_freq, ul_freq))| MonitorDlUlPair {
                    dl: DemodulatorChannel::new(
                        fft_planner,
                        rx_fcfb_params,
                        *dl_freq,
                        demodulator::Mode::DlUnsynchronized,
                        phy_config.monitor_carrier_numbers.get(i).copied().unwrap_or(0),
                    ),
                    ul: ul_freq.as_ref().map(|ul_freq| {
                        DemodulatorChannel::new(
                            fft_planner,
                            rx_fcfb_params,
                            *ul_freq,
                            demodulator::Mode::Idle,
                            phy_config.monitor_carrier_numbers.get(i).copied().unwrap_or(0),
                        )
                    }),
                })
                .collect(),

            ul_demodulators: phy_config
                .bs_ul_frequencies
                .iter()
                .zip(phy_config.bs_carrier_numbers.iter().copied())
                .map(|(ul_freq, carrier_num)| {
                    DemodulatorChannel::new(fft_planner, rx_fcfb_params, *ul_freq, demodulator::Mode::Ul, carrier_num)
                })
                .collect(),
        }
    }

    /// Take over the stream position of the channelizer this one replaces (live ppm change).
    fn continue_from(&mut self, old: RxDsp) {
        // Each channel sees the same continuous stream of absolute input sample
        // numbers. A fresh clock would interpret the entire uptime as an RX gap.
        for (next, previous) in self.ul_demodulators.iter_mut().zip(&old.ul_demodulators) {
            next.demodulator.continue_timing_from(&previous.demodulator);
        }
        if old.rx_buffer.len() == self.rx_buffer.len() {
            self.rx_buffer = old.rx_buffer;
            self.rx_buffer_i = old.rx_buffer_i;
        }
        self.rx_block_count = old.rx_block_count;
    }

    fn process_block(&mut self, sdr: &mut soapyio::SoapyIo) -> Result<bool, RxTxDevError> {
        self.receive_block(sdr)?;

        let fcfb_result = self.rx_fcfb.process(&self.rx_buffer[..], self.rx_block_count);

        let mut continue_processing = true;

        for pair in self.monitors.iter_mut() {
            let continue_dl = pair.dl.process(fcfb_result, self.rx_block_count);
            if let Some(ul) = &mut pair.ul {
                ul.demodulator.sync_to_demodulator(&pair.dl.demodulator);
                continue_processing = ul.process(fcfb_result, self.rx_block_count) && continue_processing;
            } else {
                continue_processing = continue_dl && continue_processing;
            }
        }

        for demod in self.ul_demodulators.iter_mut() {
            continue_processing = demod.process(fcfb_result, self.rx_block_count) && continue_processing;
        }

        Ok(continue_processing)
    }

    fn receive_block(&mut self, sdr: &mut soapyio::SoapyIo) -> Result<(), RxTxDevError> {
        self.rx_block_count += 1;

        // Copy overlapping part from previous block to the beginning
        self.rx_buffer
            .copy_within(self.rx_block_size.new..self.rx_block_size.new + self.rx_block_size.overlap, 0);
        self.rx_buffer_i = self.rx_block_size.overlap;

        loop {
            let result = sdr.receive(&mut self.rx_buffer[self.rx_buffer_i..])?;

            let block_size = self.rx_block_size.new as SampleCount;
            let expected_count = self.rx_block_count as SampleCount * block_size + self.rx_buffer_i as SampleCount;
            let samples_lost = result.count - expected_count;
            if samples_lost != 0 {
                // Samples have been lost.
                // Mark RX buffer as empty and skip the right number of samples
                // to receive the next full processing block in the next iteration.

                // Expected sample count for the next read,
                // assuming no more samples are lost.
                let next_count = result.count + result.len as SampleCount;
                // div_euclid always rounds down (towards negative numbers),
                // so use it with negations to round up to the next block.
                let next_possible_block = -next_count.div_euclid(-block_size) + 1;
                let next_block_beginning = next_possible_block * block_size;

                let mut samples_to_skip = next_block_beginning - next_count;

                tracing::warn!(
                    "Lost {} samples, skipping {} more samples and {} processing blocks",
                    samples_lost,
                    samples_to_skip,
                    next_possible_block - self.rx_block_count
                );

                self.rx_block_count = next_possible_block;
                self.rx_buffer_i = 0;

                // Repeat reads until the correct number of samples has been skipped.
                // samples_to_skip lands in [new, 2*new) but rx_buffer only holds
                // new+overlap (= 4/3*new with Overlap::O1_4), so it can be larger than
                // the buffer. We are only discarding samples here, so clamp each read to
                // the buffer and let the loop take more than one pass.
                debug_assert!(
                    !self.rx_buffer.is_empty(),
                    "rx_buffer must be non-empty, otherwise skipping never makes progress"
                );
                while samples_to_skip > 0 {
                    let skip_now = (samples_to_skip as usize).min(self.rx_buffer.len());
                    let result = sdr.receive(&mut self.rx_buffer[0..skip_now])?;
                    samples_to_skip -= result.len as SampleCount;
                }
            } else {
                self.rx_buffer_i += result.len;
                if self.rx_buffer_i == self.rx_buffer.len() {
                    // tracing::trace!("Received processing block {} ({} samples in SDR buffer)",
                    //     self.rx_block_count,
                    //     // incorrect if time is not available but does not really matter
                    //     sdr.rx_current_count().unwrap_or(0) - (result.count + result.len as SampleCount - 1),
                    // );
                    return Ok(());
                }
            }
        }
    }

    /// Wideband power (dBFS) and DC/LO leak (dB) of the most recently received RX block, for
    /// the gain calibration sweep. Reads the "new samples" region the channeliser just filled;
    /// read-only and cheap (one pass over the block), so it is safe on the PHY tick.
    fn measure_last_block(&self) -> Option<(f32, f32)> {
        let start = self.rx_block_size.overlap;
        let end = start + self.rx_block_size.new;
        let slice = self.rx_buffer.get(start..end)?;
        if slice.is_empty() {
            return None;
        }
        Some((calibration::block_power_dbfs(slice), calibration::block_dc_leak_db(slice)))
    }

    /// Slots skipped over lost samples, as seen by the uplink demodulators (they share timing,
    /// so take the largest count rather than summing per carrier).
    fn take_skipped_slots(&mut self) -> u32 {
        self.ul_demodulators
            .iter_mut()
            .map(|d| d.demodulator.take_skipped_slots())
            .max()
            .unwrap_or(0)
    }

    fn take_slot_bits<'a>(&'a mut self) -> Vec<Option<RxSlotBits<'a>>> {
        // TODO: avoid dynamic allocation here?
        let mut slot_bits = Vec::with_capacity(2 * self.monitors.len() + self.ul_demodulators.len());

        for pair in self.monitors.iter_mut() {
            slot_bits.push(pair.dl.demodulator.take_demodulated_slot());
            slot_bits.push(if let Some(ul) = &mut pair.ul {
                ul.demodulator.take_demodulated_slot()
            } else {
                None
            });
        }

        for demod in self.ul_demodulators.iter_mut() {
            slot_bits.push(demod.demodulator.take_demodulated_slot());
        }

        slot_bits
    }
}

struct TxDsp {
    fcfb: fcfb::SynthesisOutputProcessor,
    block_count: fcfb::BlockCount,
    initial_time: i64,
    modulators: Vec<ModulatorChannel>,
    monitor: Option<TxSignalMonitor>,
    /// Scratch buffer reused for cloning the fcfb output when the TX monitor
    /// wants to inspect it. Kept on the struct so we don't allocate on every
    /// monitored block; capacity grows once to fcfb output_block_size and stays.
    tx_signal_scratch: Vec<ComplexSample>,
    /// Rate limit for the "too late" warning.
    late_log_next: std::time::Instant,
    /// Added to every TX sample (`tx_dc_offset_i` / `_q`): cancels the SDR's carrier leakage.
    dc_offset: ComplexSample,
}

impl TxDsp {
    fn new(fft_planner: &mut FftPlanner, sdr_sample_rate: f64, center_frequency: f64, phy_config: &PhyConfig, telemetry: Option<TelemetrySink>, etsi_tx_measurement: bool) -> Self {
        let fcfb_params = fcfb::SynthesisOutputParameters {
            ifft_size: (sdr_sample_rate / 500.0).round() as usize,
            center_frequency,
            sample_rate: sdr_sample_rate,
            overlap: fcfb::Overlap::O1_4,
        };

        let fcfb = fcfb::SynthesisOutputProcessor::new(fft_planner, fcfb_params);

        let mut modulators = Vec::<ModulatorChannel>::new();
        for dl_freq in phy_config.bs_dl_frequencies {
            modulators.push(ModulatorChannel::new(fft_planner, fcfb_params, *dl_freq, modulator::Mode::Dl));
        }

        let carriers = phy_config
            .bs_carrier_numbers
            .iter()
            .copied()
            .zip(phy_config.bs_dl_frequencies.iter().copied())
            .collect::<Vec<_>>();
        let monitor = telemetry.map(|sink| {
            TxSignalMonitor::new(
                fft_planner,
                sink,
                sdr_sample_rate as RealSample,
                center_frequency,
                carriers,
                etsi_tx_measurement,
            )
        });

        Self {
            fcfb,
            block_count: 0,
            initial_time: 0, // TODO: get it from RX
            modulators,
            monitor,
            tx_signal_scratch: Vec::new(),
            late_log_next: std::time::Instant::now(),
            dc_offset: ComplexSample::ZERO,
        }
    }

    /// Set the TX DC offset (I, Q in parts of full scale).
    fn set_dc_offset(&mut self, (i, q): (f64, f64)) {
        self.dc_offset = ComplexSample { re: i as RealSample, im: q as RealSample };
    }

    /// Take over the stream position of the synthesizer this one replaces (live ppm change).
    fn continue_from(&mut self, old: TxDsp) {
        self.block_count = old.block_count;
        self.initial_time = old.initial_time;
        self.dc_offset = old.dc_offset;
    }

    /// How many timeslots the stack's next TX slot lies before the earliest slot the SDR can
    /// still take (`dmin` blocks after its current time). 0 when on time or not yet started.
    fn stack_slots_behind(&self, sdr: &soapyio::SoapyIo, tx_slot: &[TxSlotBits]) -> Result<i64, RxTxDevError> {
        let (Some(slot), Some(modulator)) = (tx_slot.first(), self.modulators.first()) else {
            return Ok(0);
        };
        // Nothing is anchored until TX has produced its first block.
        if !sdr.tx_possible() || self.block_count == 0 {
            return Ok(0);
        }
        let current_block = sdr.tx_current_count()?.div_euclid(self.fcfb.output_block_size() as SampleCount);
        // Same sample scale the modulator uses: block * input block length, slot * SAMPLES_SLOT.
        let earliest = (current_block + Self::DMIN) * modulator.block_len as SampleCount;
        // Round up: a slot that starts before `earliest` would lose its first blocks, so it
        // counts as behind too. Rounding down left the stack one partial slot short after a
        // catch-up, and the first TX block of every slot then stayed "too late" for good.
        let earliest_slot = -(-earliest).div_euclid(modulator::SAMPLES_SLOT);
        let air_slot = earliest_slot.rem_euclid(i64::from(tetra_core::tdma_time::TIME_INT_WRAP)) as i32;
        let behind = i64::from(tetra_core::tdma_time::time_int_diff(air_slot, slot.time.to_int()));
        // A huge gap means the clocks are not comparable (e.g. a re-anchor); don't spin on it.
        Ok(if (1..=4 * 18).contains(&behind) { behind } else { 0 })
    }

    /// How many blocks in the future TX blocks must be produced, minimum.
    const DMIN: fcfb::BlockCount = 2;

    fn process_block(
        &mut self,
        sdr: &mut soapyio::SoapyIo,
        latest_rx_block: Option<fcfb::BlockCount>,
        tx_slot: &[TxSlotBits],
    ) -> Result<bool, RxTxDevError> {
        let current_sample = sdr.tx_current_count()?;
        // Current time as block count
        let current_block = current_sample.div_euclid(self.fcfb.output_block_size() as SampleCount);

        let d = self.block_count - current_block;
        // Skip TX blocks in the past or in too near future
        let dmin = Self::DMIN;
        if d < dmin {
            let new_block_count = current_block + dmin;
            let skipped = new_block_count - self.block_count;
            if may_warn_catch_up(&mut self.late_log_next) {
                tracing::warn!("Too late to produce TX block {}, skipping {} TX blocks", self.block_count, skipped);
            } else {
                tracing::debug!("Too late to produce TX block {}, skipping {} TX blocks", self.block_count, skipped);
            }
            self.block_count = new_block_count;
        }
        // Limit how far into future TX blocks are generated
        let dmax = 60;
        if d > dmax {
            return Ok(false);
        }
        // Also limit how far from the latest RX block TX blocks are generated.
        // This prevents TX from ending up in an infinite loop
        // which does not give a chance for RX signal to get processed.
        //
        // This is not strictly necessary right now but might become useful
        // with different modulator operating modes in the future.
        //
        // Maybe the limit using hardware time above is redundant.
        if let Some(latest_rx_block) = latest_rx_block {
            let d_rx = self.block_count - latest_rx_block;
            if d_rx > dmax {
                return Ok(false);
            }
        }

        // Multi-carrier synthesis must be atomic: every modulator contributes to the shared FCFB
        // exactly once per block, or not at all. Previously each modulator added its contribution
        // the moment its own block was ready; if a *later* carrier then returned "not ready" this
        // function bailed after the earlier carriers had already committed, and on the next call
        // those carriers committed a second time — malforming whichever carrier came first in
        // iteration order (reversing the order moved the defect with it). razvanzeces/flowstation#51.
        //
        // So prepare every carrier's block first — idempotent, an already-prepared carrier is left
        // untouched while a slower one catches up — and only once all are ready commit them
        // together in a second pass.
        let mut all_ready = true;
        for (modulator, tx_slot) in self.modulators.iter_mut().zip(tx_slot) {
            if !modulator.prepare(self.block_count, tx_slot) {
                all_ready = false;
            }
        }
        if !all_ready {
            return Ok(false);
        }
        for modulator in &mut self.modulators {
            modulator.commit(&mut self.fcfb, self.block_count);
        }

        // Cheap upfront check: if the TX monitor isn't due to emit yet, skip the
        // whole observation path including the Vec clone. Without this guard we
        // were allocating ~5 KB per TX block (≈600 blocks/sec at 600 kHz sample
        // rate) just to feed an observer that only fires every 200 ms — pure
        // waste, and on slower hosts (RPi 4) it was the difference between
        // keeping up with the TX timeline and hitting "Too late to produce TX
        // block N" warnings every few seconds. See FH-BUG (ES4TIX) for the
        // v0.2.2 regression report.
        let want_monitor = self.monitor.as_ref().map(|m| m.should_emit()).unwrap_or(false);
        // A DC offset changes the samples, so it goes through the scratch copy like the monitor.
        let use_scratch = want_monitor || self.dc_offset != ComplexSample::ZERO;

        // Compute sample count using the (still-current) block_count before we
        // bump it, otherwise sdr.transmit gets a count that's one block ahead.
        let block_count_now = self.block_count;

        // fcfb.process() is NOT idempotent — calling it twice on the same block
        // yields zeros the second time (it transitions Output → Clear). So we
        // call it exactly once. When the monitor is active, we copy into the
        // scratch buffer (reused across blocks, allocates once); otherwise we
        // hand the &[ComplexSample] straight to sdr.transmit.
        if use_scratch {
            self.tx_signal_scratch.clear();
            self.tx_signal_scratch.extend_from_slice(self.fcfb.process());
            add_dc_offset(&mut self.tx_signal_scratch, self.dc_offset);
            if want_monitor && let Some(monitor) = self.monitor.as_mut() {
                monitor.observe(&self.tx_signal_scratch, tx_slot, self.block_count);
            }
        }

        // Increment block count before calling sdr.transmit with ?,
        // so we do not end up producing the same block again even if transmit fails.
        self.block_count += 1;

        if use_scratch {
            let sdr_sample_count = self.tx_signal_scratch.len() as SampleCount * block_count_now;
            sdr.transmit(&self.tx_signal_scratch, Some(sdr_sample_count))?;
        } else {
            let tx_signal = self.fcfb.process();
            let sdr_sample_count = tx_signal.len() as SampleCount * block_count_now;
            sdr.transmit(tx_signal, Some(sdr_sample_count))?;
        }

        // tracing::trace!("Produced transmit block {} ({} samples in future)",
        //     self.block_count - 1,
        //     sdr_sample_count - sdr.tx_current_count().unwrap_or(0),
        // );

        Ok(true)
    }
}

/// The last `max` points as interleaved I/Q integers for the dashboard (clamped to ±1.5).
fn encode_constellation(points: &[ComplexSample], max: usize, scale: RealSample) -> Vec<i16> {
    let from = points.len().saturating_sub(max);
    let enc = |v: RealSample| (v.clamp(-1.5, 1.5) * scale).round().clamp(i16::MIN as RealSample, i16::MAX as RealSample) as i16;
    points[from..].iter().flat_map(|p| [enc(p.re), enc(p.im)]).collect()
}

/// Add the TX DC offset to every sample (nothing to do for zero).
fn add_dc_offset(samples: &mut [ComplexSample], dc: ComplexSample) {
    if dc == ComplexSample::ZERO {
        return;
    }
    for s in samples.iter_mut() {
        *s += dc;
    }
}

struct DemodulatorChannel {
    downconverter: fcfb::AnalysisOutputProcessor,
    demodulator: demodulator::Demodulator,
}

impl DemodulatorChannel {
    fn new(
        fft_planner: &mut FftPlanner,
        analysis_in_params: fcfb::AnalysisInputParameters,
        frequency: f64,
        mode: demodulator::Mode,
        carrier_num: u16,
    ) -> Self {
        Self {
            downconverter: fcfb::AnalysisOutputProcessor::new_with_frequency(
                fft_planner,
                analysis_in_params,
                demodulator::SAMPLE_RATE,
                frequency,
                Some(25000.0),
            ),
            demodulator: demodulator::Demodulator::new(mode, carrier_num),
        }
    }

    /// Return true if processing should be continued,
    /// false if a new demodulated slot is available.
    fn process(&mut self, fcfb_result: &fcfb::AnalysisIntermediateResult, block_count: fcfb::BlockCount) -> bool {
        let samples = self.downconverter.process(fcfb_result);
        for (i, sample) in samples.iter().enumerate() {
            // TODO: include delay of FCFB in sample count
            self.demodulator.sample(
                *sample,
                block_count as SampleCount * samples.len() as SampleCount + i as SampleCount,
            );
        }
        !self.demodulator.demodulated_slot_available()
    }
}

struct ModulatorChannel {
    upconverter: fcfb::SynthesisInputProcessor,
    modulator: modulator::Modulator,
    /// Buffer for modulated signal at modulator sample rate.
    buffer: fcfb::InputBuffer,
    /// How much of buffer is filled
    buffer_i: usize,
    /// Modulator-rate samples per TX block.
    block_len: usize,
    /// This carrier's block is fully modulated and waiting for the other carriers before it is
    /// committed to the shared FCFB. Keeps `prepare` idempotent across the passes where another
    /// carrier is still catching up, so a prepared block is never re-modulated or double-committed.
    ready: bool,
}

impl ModulatorChannel {
    fn new(
        fft_planner: &mut FftPlanner,
        synthesis_out_params: fcfb::SynthesisOutputParameters,
        frequency: f64,
        mode: modulator::Mode,
    ) -> Self {
        let upconverter = fcfb::SynthesisInputProcessor::new_with_frequency(
            fft_planner,
            synthesis_out_params,
            modulator::SAMPLE_RATE,
            frequency,
            Some(25000.0),
        );
        let mut buffer = upconverter.make_input_buffer();
        let block_len = buffer.buffer_in().len();
        Self {
            buffer,
            buffer_i: 0,
            block_len,
            upconverter,
            modulator: modulator::Modulator::new(mode),
            ready: false,
        }
    }

    /// Modulate this carrier's block into its own buffer, without touching the shared FCFB.
    /// Returns true once the block is complete. Idempotent: a block already prepared is left as
    /// it is, so it is safe to call again on later passes while another carrier catches up. On
    /// `NeedMoreData` it returns false with the partially filled buffer preserved, and resumes
    /// from there on the next call.
    fn prepare(&mut self, block_count: fcfb::BlockCount, tx_slot: &TxSlotBits) -> bool {
        if self.ready {
            return true;
        }
        let buf = self.buffer.buffer_in();
        while self.buffer_i < buf.len() {
            // TODO: include delay of FCFB in sample count
            match self.modulator.sample(
                block_count as SampleCount * buf.len() as SampleCount + self.buffer_i as SampleCount,
                tx_slot,
            ) {
                Ok(sample) => {
                    buf[self.buffer_i] = sample;
                    self.buffer_i += 1;
                }
                Err(modulator::Error::NeedMoreData) => {
                    return false;
                }
            }
        }
        self.ready = true;
        true
    }

    /// Commit this carrier's prepared block to the shared FCFB exactly once, then reset for the
    /// next block. Must only be called after `prepare` has returned true for every carrier.
    fn commit(&mut self, fcfb: &mut fcfb::SynthesisOutputProcessor, block_count: fcfb::BlockCount) {
        debug_assert!(self.ready, "committing an unprepared modulator block");
        fcfb.add(self.upconverter.process(self.buffer.buffer(), block_count));

        let _ = self.buffer.prepare_for_new_samples();
        self.buffer_i = 0;
        self.ready = false;
    }
}

struct MonitorDlUlPair {
    dl: DemodulatorChannel,
    ul: Option<DemodulatorChannel>,
}

// ── TX signal monitor ─────────────────────────────────────────────────────
//
// Snapshots the complex baseband samples that FlowStation generates BEFORE they
// reach the SDR. Works on any radio (LimeSDR, SXceiver, µCell, USRP, Pluto) because
// the analysis is purely internal — we look at our own DSP output, not at anything
// the radio reads back.
//
// Each snapshot emits one of two TelemetryEvent variants — TxVisual (fast,
// ~5 Hz, carries spectrum + IQ) or TxQuality (slow, ~1 Hz, carries derived
// metrics). Split this way so the dashboard can animate the graphics live
// while keeping the numeric readouts calm.
//
// Both paths share the FFT and constellation recovery, so when both are due
// in the same call they are computed once and emitted in two messages.

struct TxSignalMonitor {
    sink: TelemetrySink,
    sample_rate: RealSample,
    center_frequency: f64,
    carriers: Vec<(u16, f64)>,
    fft: std::sync::Arc<dyn rustfft::Fft<RealSample>>,
    fft_buffer: Vec<ComplexSample>,
    window: Vec<RealSample>,
    /// Consecutive TX blocks collected for one snapshot where a single block is shorter than
    /// the FFT (450 samples at 300 kHz). Empty at rates whose blocks are long enough.
    collected: Vec<ComplexSample>,
    /// The block that continues `collected`.
    collected_next: fcfb::BlockCount,
    constellation_history: Vec<ComplexSample>,
    last_constellation_carrier: Option<u16>,
    /// Wall-clock time of the next allowed *visual* emission (spectrum + IQ).
    /// Rate-limiting on block_count is brittle because block size varies with
    /// sample rate (at 600 kHz one block is ~1.5 ms, at 2 MHz it's ~0.45 ms).
    /// Using wall-clock time gives a stable emit rate regardless of SDR config.
    next_visual_emit: std::time::Instant,
    /// Wall-clock time of the next allowed *quality* emission (EVM, PAPR, etc).
    /// Slower than visual so the numeric readouts don't flicker.
    next_quality_emit: std::time::Instant,
    /// Visual cadence — fast enough for fluid animation but not so fast that
    /// the FFT cost dominates. ~200 ms = 5 Hz feels live.
    visual_interval: std::time::Duration,
    /// Quality cadence — slower so the dashboard numbers settle. 1 s is the
    /// natural human-readable rate; combined with the front-end smoothing window
    /// it ends up looking rock-stable.
    quality_interval: std::time::Duration,
    /// Vector error measurement (ETSI TS 100 392-2 clause 6.6.1.2) over one burst of
    /// consecutive blocks, once per `quality_interval`, computed on its own thread.
    /// `None` when `etsi_tx_measurement` is off: then nothing of it runs.
    burst: Option<BurstCapture>,
}

/// Latest vector error measurement: when, the result, and the carrier it was measured on.
type BurstResult = Option<(std::time::Instant, tx_vector_error::VectorError, Option<(u16, f64)>)>;

/// Collects consecutive TX blocks for one burst and hands them to the measuring thread, so the
/// TX path only copies samples.
struct BurstCapture {
    samples: Vec<ComplexSample>,
    len: usize,
    collecting: bool,
    next: std::time::Instant,
    carrier: Option<(u16, f64)>,
    tx: Option<std::sync::mpsc::SyncSender<(Vec<ComplexSample>, f64, Option<(u16, f64)>)>>,
    result: std::sync::Arc<std::sync::Mutex<BurstResult>>,
}

impl BurstCapture {
    /// A result older than this is not shown (the measuring thread fell behind or stopped).
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3);

    fn new(sample_rate: RealSample, carrier: Option<(u16, f64)>) -> Self {
        let sps = sample_rate / tx_vector_error::SYMBOL_RATE;
        let symbols = tx_vector_error::BURST_SYMBOLS + 2 * (tx_vector_error::FILTER_SPAN_SYMBOLS + 1) + 4;
        let len = (symbols as RealSample * sps).ceil() as usize;
        let result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (tx, rx) = std::sync::mpsc::sync_channel::<(Vec<ComplexSample>, f64, Option<(u16, f64)>)>(1);
        let out = result.clone();
        let spawned = std::thread::Builder::new().name("tx-vector-error".into()).spawn(move || {
            let taps = tx_vector_error::rrc_taps(sample_rate, tx_vector_error::FILTER_SPAN_SYMBOLS);
            while let Ok((samples, offset_hz, carrier)) = rx.recv() {
                let mixed;
                let input = if offset_hz.abs() > 1.0 {
                    mixed = tx_vector_error::downconvert(&samples, offset_hz, sample_rate);
                    &mixed
                } else {
                    &samples
                };
                if let Some(ve) = tx_vector_error::measure(input, sample_rate, &taps)
                    && let Ok(mut g) = out.lock()
                {
                    *g = Some((std::time::Instant::now(), ve, carrier));
                }
            }
        });
        Self {
            samples: Vec::new(),
            len,
            collecting: false,
            next: std::time::Instant::now(),
            carrier,
            tx: spawned.ok().map(|_| tx),
            result,
        }
    }

    fn due(&self, now: std::time::Instant) -> bool {
        self.tx.is_some() && (self.collecting || now >= self.next)
    }

    /// Take the block if a burst is being collected (or one is due), and send a complete one.
    fn push(&mut self, block: &[ComplexSample], now: std::time::Instant, center_frequency: f64) {
        let Some(tx) = self.tx.as_ref() else { return };
        if !self.collecting {
            if now < self.next {
                return;
            }
            self.collecting = true;
            self.samples.clear();
            self.next = now + std::time::Duration::from_secs(1);
        }
        self.samples.extend_from_slice(block);
        if self.samples.len() >= self.len {
            self.collecting = false;
            let offset = self.carrier.map_or(0.0, |(_, f)| f - center_frequency);
            // A busy measuring thread just skips this burst.
            let _ = tx.try_send((std::mem::take(&mut self.samples), offset, self.carrier));
        }
    }

    fn latest(&self) -> BurstResult {
        let g = self.result.lock().ok()?;
        g.as_ref().filter(|(t, _, _)| t.elapsed() < Self::MAX_AGE).cloned()
    }
}

impl TxSignalMonitor {
    const FFT_LEN: usize = 512;
    const CONSTELLATION_POINTS: usize = 192;
    const CONSTELLATION_ENCODE_SCALE: RealSample = 32767.0 / 1.5;

    fn new(
        fft_planner: &mut FftPlanner,
        sink: TelemetrySink,
        sample_rate: RealSample,
        center_frequency: f64,
        carriers: Vec<(u16, f64)>,
        etsi_tx_measurement: bool,
    ) -> Self {
        let fft = fft_planner.plan_fft_forward(Self::FFT_LEN);
        let window = (0..Self::FFT_LEN)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * i as RealSample / (Self::FFT_LEN - 1) as RealSample;
                0.5 - 0.5 * phase.cos()
            })
            .collect();
        let burst = etsi_tx_measurement.then(|| BurstCapture::new(sample_rate, carriers.first().copied()));
        Self {
            sink,
            sample_rate,
            center_frequency,
            carriers,
            fft,
            fft_buffer: vec![ComplexSample::ZERO; Self::FFT_LEN],
            window,
            collected: Vec::new(),
            collected_next: 0,
            constellation_history: Vec::with_capacity(Self::CONSTELLATION_POINTS),
            last_constellation_carrier: None,
            next_visual_emit: std::time::Instant::now(),
            next_quality_emit: std::time::Instant::now(),
            visual_interval: std::time::Duration::from_millis(200),
            quality_interval: std::time::Duration::from_millis(1000),
            burst,
        }
    }

    /// Switch the burst measurement on or off (off drops it and ends its thread).
    fn set_etsi(&mut self, on: bool) {
        if on && self.burst.is_none() {
            self.burst = Some(BurstCapture::new(self.sample_rate, self.carriers.first().copied()));
        } else if !on {
            self.burst = None;
        }
    }

    /// Cheap predicate: would a call to `observe()` actually emit anything
    /// right now? Used by the hot TX path to skip an expensive Vec clone when
    /// no telemetry is due.
    fn should_emit(&self) -> bool {
        let now = std::time::Instant::now();
        now >= self.next_visual_emit || now >= self.next_quality_emit || self.burst.as_ref().is_some_and(|b| b.due(now))
    }

    fn observe(&mut self, samples: &[ComplexSample], _tx_slots: &[TxSlotBits], block_count: fcfb::BlockCount) {
        let now = std::time::Instant::now();
        if let Some(burst) = self.burst.as_mut() {
            burst.push(samples, now, self.center_frequency);
        }
        let need_visual = now >= self.next_visual_emit;
        let need_quality = now >= self.next_quality_emit;
        if !need_visual && !need_quality {
            return;
        }
        if samples.len() >= Self::FFT_LEN {
            self.snapshot(samples, now, need_visual, need_quality);
            return;
        }

        // At low sample rates one block is too short for the FFT: collect consecutive blocks.
        // The snapshot stays due until it is sent, so the TX path keeps handing blocks over.
        if block_count != self.collected_next {
            self.collected.clear();
        }
        self.collected_next = block_count + 1;
        self.collected.extend_from_slice(samples);
        if self.collected.len() >= Self::FFT_LEN {
            let collected = std::mem::take(&mut self.collected);
            self.snapshot(&collected, now, need_visual, need_quality);
            // Keep the allocation for the next snapshot.
            self.collected = collected;
            self.collected.clear();
        }
    }

    /// Analyse at least `FFT_LEN` consecutive samples and send the events that are due.
    fn snapshot(&mut self, samples: &[ComplexSample], now: std::time::Instant, need_visual: bool, need_quality: bool) {
        // ── Power statistics (cheap; needed for both visual & quality) ────
        // Visual needs RMS/peak for the topbar; Quality also needs them
        // (PAPR = peak - rms) and a few derived sums.
        let mut peak2: RealSample = 0.0;
        let mut sum2: RealSample = 0.0;
        // Mean accumulators for DC offset & IQ-balance estimation (only used
        // by the quality path, but the inner loop is so tight that splitting
        // would cost more in code complexity than the few extra adds save).
        let mut sum_i: RealSample = 0.0;
        let mut sum_q: RealSample = 0.0;
        let mut sum_i2: RealSample = 0.0;
        let mut sum_q2: RealSample = 0.0;
        let mut sum_iq: RealSample = 0.0;
        let n = samples.len() as RealSample;
        for sample in samples {
            let p = sample.norm_sqr();
            peak2 = peak2.max(p);
            sum2 += p;
            if need_quality {
                sum_i += sample.re;
                sum_q += sample.im;
                sum_i2 += sample.re * sample.re;
                sum_q2 += sample.im * sample.im;
                sum_iq += sample.re * sample.im;
            }
        }
        let rms = (sum2 / n).sqrt();
        let rms_dbfs = 20.0 * rms.max(1.0e-12).log10();
        let peak_dbfs = 20.0 * peak2.sqrt().max(1.0e-12).log10();

        // ── FFT (needed for spectrum AND for carrier-leak/OBW) ────────────
        // Take the centre FFT_LEN samples (avoids the band-edges of overlap-add
        // fcfb output where amplitude is artificially reduced).
        let start = (samples.len() - Self::FFT_LEN) / 2;
        for i in 0..Self::FFT_LEN {
            self.fft_buffer[i] = samples[start + i] * self.window[i];
        }
        self.fft.process(&mut self.fft_buffer);

        // Linear magnitude² in unshifted order — reused below.
        let mut mag2 = vec![0.0_f32; Self::FFT_LEN];
        for i in 0..Self::FFT_LEN {
            let m = self.fft_buffer[i].norm() / Self::FFT_LEN as RealSample;
            mag2[i] = m * m;
        }

        // dB-tenths spectrum, fftshift'd (DC in middle, negative freqs on left).
        let spectrum_db_tenths: Vec<i16> = (0..Self::FFT_LEN)
            .map(|i| {
                let idx = (i + Self::FFT_LEN / 2) % Self::FFT_LEN;
                let m = mag2[idx].sqrt();
                (20.0 * m.max(1.0e-12).log10() * 10.0)
                    .round()
                    .clamp(i16::MIN as RealSample, i16::MAX as RealSample) as i16
            })
            .collect();

        // Constellation recovery is also needed for the visual path AND for EVM.
        // In multi-carrier mode the monitor sees the aggregate SDR-centered signal,
        // so a configured carrier at e.g. -25 kHz would otherwise rotate into a
        // ring and produce bogus EVM. Pick the strongest configured carrier and
        // mix it down before doing symbol-rate IQ/EVM.
        let constellation_carrier = self.select_constellation_carrier(&mag2);
        if constellation_carrier.is_some()
            && let Some(burst) = self.burst.as_mut()
        {
            burst.carrier = constellation_carrier;
        }
        let mixed_samples;
        let constellation_samples = if let Some((_, carrier_freq_hz)) = constellation_carrier {
            let offset_hz = (carrier_freq_hz - self.center_frequency) as RealSample;
            if offset_hz.abs() > 1.0 {
                mixed_samples = self.downconvert_samples(samples, offset_hz);
                mixed_samples.as_slice()
            } else {
                samples
            }
        } else {
            samples
        };
        self.reset_constellation_history_if_needed(constellation_carrier.map(|(carrier_num, _)| carrier_num));
        let (constellation_iq, snapshot_evm_pct) = self.measured_constellation_with_evm(constellation_samples);
        // The burst measurement (receive filter, clause 6.6.1.2) replaces the snapshot
        // constellation once it has a result: the snapshot samples the transmit-filtered signal
        // without a receive filter, so its points scatter by inter-symbol interference.
        let latest = self.burst.as_ref().and_then(|b| b.latest());
        let etsi = self.burst.is_some();
        let constellation_iq = match &latest {
            Some((_, ve, _)) => encode_constellation(&ve.points, Self::CONSTELLATION_POINTS, Self::CONSTELLATION_ENCODE_SCALE),
            None => constellation_iq,
        };
        let constellation_carrier = latest.as_ref().map_or(constellation_carrier, |(_, _, c)| *c);

        // ── Fast visual emit ─────────────────────────────────────────────
        if need_visual {
            self.next_visual_emit = now + self.visual_interval;
            self.sink.send(TelemetryEvent::TxVisual {
                sample_rate: self.sample_rate,
                center_freq_hz: self.center_frequency,
                carriers: self.carriers.clone(),
                constellation_carrier,
                rms_dbfs,
                peak_dbfs,
                spectrum_db_tenths,
                constellation_iq,
            });
        }

        // ── Slow quality emit ────────────────────────────────────────────
        if need_quality {
            self.next_quality_emit = now + self.quality_interval;

            // PAPR
            let papr_db = peak_dbfs - rms_dbfs;

            // DC offset
            let dc_offset_i = sum_i / n;
            let dc_offset_q = sum_q / n;

            // IQ amplitude imbalance (Var(I) vs Var(Q) in dB).
            let var_i = (sum_i2 / n) - dc_offset_i * dc_offset_i;
            let var_q = (sum_q2 / n) - dc_offset_q * dc_offset_q;
            let iq_amplitude_imbalance_db = if var_i > 1.0e-12 && var_q > 1.0e-12 {
                10.0 * (var_i / var_q).log10()
            } else {
                0.0
            };

            // IQ phase imbalance via E[I·Q] normalized by sqrt(Var(I)·Var(Q)).
            let cov_iq = (sum_iq / n) - dc_offset_i * dc_offset_q;
            let phase_sin = if var_i > 1.0e-12 && var_q > 1.0e-12 {
                (cov_iq / (var_i * var_q).sqrt()).clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let iq_phase_imbalance_deg = phase_sin.asin().to_degrees();

            // With `etsi_tx_measurement`: vector error and residual carrier (|C0/C1|, in dB)
            // from the last burst, NaN (no value on the page) until the first one. Without it:
            // the snapshot readings exactly as before.
            let (evm_pct, evm_peak_pct, carrier_leakage_db) = if etsi {
                match latest.as_ref() {
                    Some((_, ve, _)) => (ve.rms * 100.0, ve.peak * 100.0, 20.0 * ve.residual_carrier.max(1.0e-6).log10()),
                    None => (RealSample::NAN, RealSample::NAN, RealSample::NAN),
                }
            } else {
                // Carrier leakage: DC-bin power vs total.
                let dc_power = mag2[0];
                let total_power: RealSample = mag2.iter().sum::<RealSample>().max(1.0e-12);
                (snapshot_evm_pct, RealSample::NAN, 10.0 * (dc_power / total_power).max(1.0e-12).log10())
            };

            // Occupied bandwidth (ETSI 99%).
            let occupied_bandwidth_hz = occupied_bandwidth(&mag2, self.sample_rate, 0.99);

            self.sink.send(TelemetryEvent::TxQuality {
                papr_db,
                evm_pct,
                evm_peak_pct,
                evm_carrier: constellation_carrier,
                dc_offset_i,
                dc_offset_q,
                iq_amplitude_imbalance_db,
                iq_phase_imbalance_deg,
                carrier_leakage_db,
                occupied_bandwidth_hz,
            });
        }
    }

    fn reset_constellation_history_if_needed(&mut self, carrier_num: Option<u16>) {
        if self.last_constellation_carrier != carrier_num {
            self.constellation_history.clear();
            self.last_constellation_carrier = carrier_num;
        }
    }

    fn select_constellation_carrier(&self, mag2_unshifted: &[RealSample]) -> Option<(u16, f64)> {
        if self.carriers.is_empty() || mag2_unshifted.len() < 8 {
            return None;
        }
        let mut best = None;
        let mut best_power = 0.0;
        for &(carrier_num, carrier_freq_hz) in &self.carriers {
            let bin = self.carrier_fft_bin(carrier_freq_hz, mag2_unshifted.len());
            let power = self.carrier_band_power(mag2_unshifted, bin, 4);
            if best.is_none() || power > best_power {
                best = Some((carrier_num, carrier_freq_hz));
                best_power = power;
            }
        }
        best
    }

    fn carrier_fft_bin(&self, carrier_freq_hz: f64, bins: usize) -> usize {
        let offset_hz = (carrier_freq_hz - self.center_frequency) as RealSample;
        let raw_bin = (offset_hz / self.sample_rate * bins as RealSample).round() as isize;
        raw_bin.rem_euclid(bins as isize) as usize
    }

    fn carrier_band_power(&self, mag2_unshifted: &[RealSample], center_bin: usize, radius_bins: isize) -> RealSample {
        let bins = mag2_unshifted.len() as isize;
        let mut power = 0.0;
        for delta in -radius_bins..=radius_bins {
            let idx = (center_bin as isize + delta).rem_euclid(bins) as usize;
            power += mag2_unshifted[idx];
        }
        power
    }

    fn downconvert_samples(&self, samples: &[ComplexSample], offset_hz: RealSample) -> Vec<ComplexSample> {
        let phase_step = -std::f32::consts::TAU * offset_hz / self.sample_rate;
        let (step_sin, step_cos) = phase_step.sin_cos();
        let step = ComplexSample {
            re: step_cos,
            im: step_sin,
        };
        let mut osc = ComplexSample { re: 1.0, im: 0.0 };
        let mut mixed = Vec::with_capacity(samples.len());
        for sample in samples {
            mixed.push(*sample * osc);
            osc *= step;
        }
        mixed
    }

    /// Recover symbol-rate IQ samples AND compute RMS-normalized EVM in one pass.
    /// Returns (interleaved I,Q,... as i16, EVM in %). EVM is computed only over the
    /// freshly-derotated symbols in this call, not over the rolling history.
    fn measured_constellation_with_evm(&mut self, samples: &[ComplexSample]) -> (Vec<i16>, f32) {
        // TETRA symbol rate is 18 kbaud (π/4-DQPSK). At our typical 600 kHz SDR
        // sample rate that's 33.3 samples/symbol.
        let samples_per_symbol = self.sample_rate / 18_000.0;
        if !samples_per_symbol.is_finite() || samples_per_symbol < 1.0 {
            return (Vec::new(), 0.0);
        }

        let Some((phase, rotation, gain)) = constellation_timing_rotation_gain(samples, samples_per_symbol) else {
            return (Vec::new(), 0.0);
        };

        let (sin_rot, cos_rot) = rotation.sin_cos();
        // Accumulators for this call's EVM computation. RMS-normalized EVM per 3GPP TS 36.104:
        //   EVM = sqrt( mean(|measured − ideal|²) / mean(|ideal|²) )
        // For π/4-DQPSK the ideal points sit on the unit circle, so mean(|ideal|²) = 1.
        let mut err_sum: RealSample = 0.0;
        let mut err_count: usize = 0;
        let mut sample_at = phase;
        while sample_at < samples.len() as RealSample {
            let idx = sample_at.round() as usize;
            if let Some(sample) = samples.get(idx) {
                let derotated = ComplexSample {
                    re: (sample.re * cos_rot + sample.im * sin_rot) / gain,
                    im: (sample.im * cos_rot - sample.re * sin_rot) / gain,
                };
                if derotated.norm() > 0.05 {
                    self.constellation_history.push(derotated);

                    // EVM: snap to nearest of 8 ideal π/4-DQPSK constellation points (unit circle)
                    // and accumulate squared error.
                    let angle = derotated.im.atan2(derotated.re).rem_euclid(std::f32::consts::TAU);
                    let ideal_angle = (angle / std::f32::consts::FRAC_PI_4).round() * std::f32::consts::FRAC_PI_4;
                    let ideal = ComplexSample {
                        re: ideal_angle.cos(),
                        im: ideal_angle.sin(),
                    };
                    let err = derotated - ideal;
                    err_sum += err.norm_sqr();
                    err_count += 1;
                }
            }
            sample_at += samples_per_symbol;
        }

        let evm_pct = if err_count >= 8 {
            // sqrt(mean squared error) * 100. Ideal-power normalization factor is 1
            // because ideal points are on the unit circle (|ideal|² = 1).
            (err_sum / err_count as RealSample).sqrt() * 100.0
        } else {
            0.0
        };

        if self.constellation_history.len() > Self::CONSTELLATION_POINTS {
            let excess = self.constellation_history.len() - Self::CONSTELLATION_POINTS;
            self.constellation_history.drain(0..excess);
        }

        let mut points = Vec::with_capacity(self.constellation_history.len() * 2);
        for sample in &self.constellation_history {
            points.push(
                (sample.re.clamp(-1.5, 1.5) * Self::CONSTELLATION_ENCODE_SCALE)
                    .round()
                    .clamp(i16::MIN as RealSample, i16::MAX as RealSample) as i16,
            );
            points.push(
                (sample.im.clamp(-1.5, 1.5) * Self::CONSTELLATION_ENCODE_SCALE)
                    .round()
                    .clamp(i16::MIN as RealSample, i16::MAX as RealSample) as i16,
            );
        }
        (points, evm_pct)
    }
}

/// Find the smallest contiguous band around the centre bin that contains the
/// requested fraction of total power. Returns the bandwidth in Hz.
///
/// Walks outward from the centre bin (DC after fftshift) by symmetric pairs,
/// integrating power until the threshold is crossed. This matches the ETSI
/// occupied-bandwidth definition (99% for OBW-99) commonly used for spectrum
/// mask compliance.
///
/// `mag2_unshifted` is the magnitude-squared spectrum in standard (non-fftshift'd)
/// FFT order — bin 0 = DC, bins 1..N/2 = positive freqs, bins N/2..N = negative.
fn occupied_bandwidth(mag2_unshifted: &[RealSample], sample_rate: RealSample, fraction: RealSample) -> RealSample {
    let n = mag2_unshifted.len();
    if n < 4 {
        return 0.0;
    }
    let total: RealSample = mag2_unshifted.iter().sum::<RealSample>();
    if total <= 1.0e-12 {
        return 0.0;
    }
    let target = total * fraction;

    // Accumulate DC bin first, then symmetric pairs (k, N-k) representing +/- k.
    let mut accum = mag2_unshifted[0];
    let half = n / 2;
    for k in 1..=half {
        if accum >= target {
            // (k-1) bins each side of DC produced the threshold crossing.
            // Bandwidth covered = (2*(k-1)+1) bins → in Hz scaled by bin spacing.
            let bins = (2 * (k - 1) + 1) as RealSample;
            return bins * sample_rate / n as RealSample;
        }
        accum += mag2_unshifted[k];
        if k != half {
            accum += mag2_unshifted[n - k];
        }
    }
    // Whole band crosses → return full sample rate as the OBW.
    sample_rate
}

/// Sweep 64 timing offsets within one symbol period to find the best constellation
/// sampling instant. For each candidate offset, we estimate the constellation rotation
/// and gain, then score by squared distance to ideal π/4-DQPSK points. Lower score = better.
fn constellation_timing_rotation_gain(
    samples: &[ComplexSample],
    samples_per_symbol: RealSample,
) -> Option<(RealSample, RealSample, RealSample)> {
    const STEPS: usize = 64;
    let mut best: Option<(RealSample, RealSample, RealSample, RealSample)> = None;

    for step in 0..STEPS {
        let phase = samples_per_symbol * step as RealSample / STEPS as RealSample;
        let points = constellation_points_for_phase(samples, samples_per_symbol, phase);
        if points.len() < 8 {
            continue;
        }
        let rotation = constellation_rotation(&points)?;
        let (sin_rot, cos_rot) = rotation.sin_cos();
        let mut radius_sum = 0.0;
        let mut radius_count = 0usize;
        for point in &points {
            let derotated = ComplexSample {
                re: point.re * cos_rot + point.im * sin_rot,
                im: point.im * cos_rot - point.re * sin_rot,
            };
            let radius = derotated.norm();
            if radius > 1.0e-5 {
                radius_sum += radius;
                radius_count += 1;
            }
        }
        if radius_count < 8 {
            continue;
        }
        let gain = radius_sum / radius_count as RealSample;
        let mut err_sum = 0.0;
        let mut err_count = 0usize;
        for point in &points {
            let derotated = ComplexSample {
                re: (point.re * cos_rot + point.im * sin_rot) / gain,
                im: (point.im * cos_rot - point.re * sin_rot) / gain,
            };
            let radius = derotated.norm();
            if radius < 0.05 {
                continue;
            }
            let angle = derotated.im.atan2(derotated.re).rem_euclid(std::f32::consts::TAU);
            let ideal = (angle / (std::f32::consts::FRAC_PI_4)).round() * std::f32::consts::FRAC_PI_4;
            let ideal_point = ComplexSample {
                re: ideal.cos(),
                im: ideal.sin(),
            };
            let err = derotated - ideal_point;
            err_sum += err.norm_sqr();
            err_count += 1;
        }
        if err_count < 8 {
            continue;
        }
        let score = err_sum / err_count as RealSample;
        match best {
            Some((best_score, _, _, _)) if score >= best_score => {}
            _ => best = Some((score, phase, rotation, gain.max(1.0e-5))),
        }
    }

    best.map(|(_, phase, rotation, gain)| (phase, rotation, gain))
}

fn constellation_points_for_phase(samples: &[ComplexSample], samples_per_symbol: RealSample, phase: RealSample) -> Vec<ComplexSample> {
    let mut points = Vec::new();
    let mut sample_at = phase;
    while sample_at < samples.len() as RealSample {
        let idx = sample_at.round() as usize;
        if let Some(sample) = samples.get(idx) {
            points.push(*sample);
        }
        sample_at += samples_per_symbol;
    }
    points
}

/// Estimate the constellation rotation by treating each point as an 8th-order vector
/// (π/4-DQPSK has 8 ideal phases) and finding the dominant angle. Returns the rotation
/// in radians (the angle that, applied as a derotation, lines points up with the
/// real and imaginary axes).
fn constellation_rotation(points: &[ComplexSample]) -> Option<RealSample> {
    let max_radius = points.iter().map(|point| point.norm()).fold(0.0, RealSample::max);
    if max_radius <= 1.0e-6 {
        return None;
    }

    let min_radius = max_radius * 0.25;
    let mut sum_re = 0.0;
    let mut sum_im = 0.0;
    let mut weight_sum = 0.0;
    for point in points {
        let radius = point.norm();
        if radius < min_radius {
            continue;
        }
        let phase = point.im.atan2(point.re) * 8.0;
        let weight = radius * radius;
        sum_re += phase.cos() * weight;
        sum_im += phase.sin() * weight;
        weight_sum += weight;
    }

    if weight_sum <= 1.0e-9 {
        None
    } else {
        Some(sum_im.atan2(sum_re) / 8.0)
    }
}

// ── SDR hardware health monitor ──────────────────────────────────────────────
//
// Polls the radio every ~5 seconds for temperature and gain readback. Designed
// to be cheap enough to run inline on the PHY tick loop — Soapy reads are typically
// sub-millisecond. Emitted as TelemetryEvent::SdrHealth so the dashboard can show
// hardware temp, real gain values, and warn the operator about thermal drift.
//
// Implemented as a separate type (not bundled into TxSignalMonitor) because:
//   1. Different cadence (5 s vs 1 s).
//   2. Different data (no DSP, just hardware introspection).
//   3. Some SDRs don't expose any sensors — we still want TX DSP metrics on those.

struct SdrHealthMonitor {
    sink: TelemetrySink,
    /// Wall-clock time of next emission. Initialised to "now-ish" so the first tick fires immediately.
    next_emit: std::time::Instant,
    /// Polling interval.
    interval: std::time::Duration,
    /// Cached TX/RX gain readback. The gains change only by an explicit live configuration
    /// change (which clears the cache, `forget_gains`), so reading them back from the SDR on every health tick is
    /// pointless — and on USB SDRs (LimeSDR Mini) each list_gains()/gain_element() call
    /// is a synchronous USB transaction taking 5-15 ms. Doing ~9 of them every 5 s on the
    /// PHY thread stalled TX block production for 45-135 ms, producing the "Too late to
    /// produce TX block, skipping N blocks" warnings every 5 s (FH-BUG-023). We now read
    /// the gains exactly once (lazily, on the first tick) and reuse the cached values.
    cached_tx_gains: Option<Vec<(String, f32)>>,
    cached_rx_gains: Option<Vec<(String, f32)>>,
}

impl SdrHealthMonitor {
    fn new(sink: TelemetrySink) -> Self {
        Self {
            sink,
            next_emit: std::time::Instant::now(),
            // 10 s rather than 5 s: temperature drifts slowly, and this halves the
            // residual PHY-thread cost of the one remaining sensor read.
            interval: std::time::Duration::from_secs(10),
            cached_tx_gains: None,
            cached_rx_gains: None,
        }
    }

    /// The gains were changed live: read them again on the next tick.
    fn forget_gains(&mut self) {
        self.cached_tx_gains = None;
        self.cached_rx_gains = None;
    }

    fn tick(&mut self, sdr: &soapyio::SoapyIo) {
        let now = std::time::Instant::now();
        if now < self.next_emit {
            return;
        }
        self.next_emit = now + self.interval;

        // Only the temperature is read live — it's a single sensor read and the value
        // genuinely changes. Gains are cached after the first read (see field docs).
        let temperature_c = sdr.read_temperature_c();

        if self.cached_tx_gains.is_none() {
            self.cached_tx_gains = Some(sdr.read_tx_gains());
        }
        if self.cached_rx_gains.is_none() {
            self.cached_rx_gains = Some(sdr.read_rx_gains());
        }
        let tx_gains = self.cached_tx_gains.clone().unwrap_or_default();
        let rx_gains = self.cached_rx_gains.clone().unwrap_or_default();

        self.sink.send(TelemetryEvent::SdrHealth {
            temperature_c,
            tx_gains,
            rx_gains,
        });
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn continuous_input_after_retune_does_not_skip_air_slots() {
        fn make(shift: f64) -> RxDsp {
            let mut planner = FftPlanner::new();
            let params = fcfb::AnalysisInputParameters {
                fft_size: 1200,
                center_frequency: 433_005_000.0 + shift,
                sample_rate: 600_000.0,
                overlap: fcfb::Overlap::O1_4,
            };
            let bank = fcfb::AnalysisInputProcessor::new(&mut planner, params);
            let size = bank.input_block_size();
            RxDsp {
                rx_fcfb: bank,
                rx_block_size: size,
                rx_buffer: vec![ComplexSample::ZERO; size.new + size.overlap],
                rx_buffer_i: 0,
                rx_block_count: 0,
                monitors: vec![],
                ul_demodulators: vec![DemodulatorChannel::new(
                    &mut planner, params, 433_025_000.0 + shift, demodulator::Mode::Ul, 1521,
                )],
            }
        }
        fn tick(rx: &mut RxDsp) {
            let n = rx.rx_block_count;
            let out = rx.rx_fcfb.process(&rx.rx_buffer, n);
            rx.ul_demodulators[0].process(out, n);
            drop(rx.take_slot_bits());
            rx.rx_block_count += 1;
        }
        let mut previous = make(0.0);
        for _ in 0..100 {
            tick(&mut previous);
        }
        assert_eq!(previous.take_skipped_slots(), 0);
        let before = previous.ul_demodulators[0].demodulator.current_slot();
        let mut next = make(500.0);
        next.continue_from(previous);
        tick(&mut next);
        assert_eq!(next.take_skipped_slots(), 0);
        assert_eq!(next.ul_demodulators[0].demodulator.current_slot(), before);
        next.rx_block_count += 100;
        tick(&mut next);
        assert!(next.take_skipped_slots() > 0, "a real gap must still be detected");
    }

    /// Our own downlink chain (modulator, 4-sample pulse filter, synthesis filter bank at
    /// 600 kHz) measured as ETSI TS 100 392-2 clause 6.6.1.2: well inside the 10 % RMS and 30 %
    /// peak vector error and the 5 % residual carrier. The snapshot EVM the RF page showed
    /// before (no receive filter, a few symbols) reads far higher on the same signal.
    #[test]
    fn our_tx_chain_meets_the_etsi_vector_error_limits() {
        let fs = 600_000.0;
        let carrier = 438_025_000.0;
        let mut planner = FftPlanner::new();
        let params = fcfb::SynthesisOutputParameters {
            ifft_size: (fs / 500.0) as usize,
            center_frequency: carrier,
            sample_rate: fs,
            overlap: fcfb::Overlap::O1_4,
        };
        let mut fcfb = fcfb::SynthesisOutputProcessor::new(&mut planner, params);
        let mut chan = ModulatorChannel::new(&mut planner, params, carrier, modulator::Mode::Dl);
        // Pseudo-random bits for every slot.
        let mut lfsr: u32 = 0x1234_5678;
        let mut slot_bits = || -> Vec<u8> {
            (0..510)
                .map(|_| {
                    lfsr ^= lfsr << 13;
                    lfsr ^= lfsr >> 17;
                    lfsr ^= lfsr << 5;
                    (lfsr & 1) as u8
                })
                .collect()
        };
        let mut time = tetra_core::TdmaTime::default();
        let mut bits = slot_bits();
        let mut out = Vec::new();
        let mut block: fcfb::BlockCount = 0;
        while out.len() < 30_000 {
            let tx = TxSlotBits { carrier_num: 1521, time, slot: Some(&bits) };
            if !chan.prepare(block, &tx) {
                time = time.add_timeslots(1);
                bits = slot_bits();
                continue;
            }
            chan.commit(&mut fcfb, block);
            out.extend_from_slice(fcfb.process());
            block += 1;
        }
        // Skip the start-up (filters filling, silence before the first slot).
        let signal = &out[10_000..];
        let taps = tx_vector_error::rrc_taps(fs as RealSample, tx_vector_error::FILTER_SPAN_SYMBOLS);
        let ve = tx_vector_error::measure(signal, fs as RealSample, &taps).expect("measured");
        eprintln!("our chain: RMS {:.2} %, peak {:.2} %, C0 {:.1} dB", ve.rms * 100.0, ve.peak * 100.0, 20.0 * ve.residual_carrier.max(1e-6).log10());
        assert!(ve.rms < 0.05, "RMS vector error {}", ve.rms);
        assert!(ve.peak < 0.15, "peak vector error {}", ve.peak);
        assert!(ve.residual_carrier < 0.01, "residual carrier {}", ve.residual_carrier);

        // A carrier off the SDR centre (ppm correction) must read the same.
        for hz in [20.0f64, 200.0, -500.0] {
            let shifted = tx_vector_error::downconvert(signal, -hz, fs as RealSample);
            let off = tx_vector_error::measure(&shifted, fs as RealSample, &taps).expect("measured");
            assert!(off.rms < 0.05 && off.peak < 0.15, "{hz} Hz off centre: RMS {} peak {}", off.rms, off.peak);
        }

        // The old snapshot reading on the same samples (one block, no receive filter).
        let (tx_sink, _rx) = crate::net_telemetry::channel::telemetry_channel();
        let mut monitor = TxSignalMonitor::new(&mut planner, tx_sink, fs as RealSample, carrier, vec![(1521, carrier)], false);
        let (_, snapshot_evm_pct) = monitor.measured_constellation_with_evm(&signal[..900]);
        eprintln!("snapshot reading: {snapshot_evm_pct:.2} %");
        assert!(snapshot_evm_pct > 2.0 * ve.rms * 100.0, "snapshot {snapshot_evm_pct} % vs {} %", ve.rms * 100.0);
    }

    #[test]
    fn a_zero_dc_offset_leaves_the_samples_alone() {
        let orig = vec![ComplexSample { re: 0.1, im: -0.2 }, ComplexSample { re: -0.3, im: 0.4 }];
        let mut v = orig.clone();
        add_dc_offset(&mut v, ComplexSample::ZERO);
        assert_eq!(v, orig);
        add_dc_offset(&mut v, ComplexSample { re: 0.01, im: -0.02 });
        assert!((v[0].re - 0.11).abs() < 1e-6 && (v[1].im - 0.38).abs() < 1e-6);
    }

    /// The RF page gets its spectrum, constellation and TX quality at every sample rate, also
    /// where one TX block is shorter than the FFT (µCell at 300 kHz: 450 samples).
    #[test]
    fn the_rf_page_gets_its_data_at_every_sample_rate() {
        let carrier = 438_025_000.0;
        for fs in [300_000.0, 512_000.0, 600_000.0, 1_000_000.0] {
            let mut planner = FftPlanner::new();
            let params = fcfb::SynthesisOutputParameters {
                ifft_size: (fs / 500.0) as usize,
                center_frequency: carrier,
                sample_rate: fs,
                overlap: fcfb::Overlap::O1_4,
            };
            let block = fcfb::SynthesisOutputProcessor::new(&mut planner, params).output_block_size();
            let (sink, source) = crate::net_telemetry::channel::telemetry_channel();
            let mut m = TxSignalMonitor::new(&mut planner, sink, fs as RealSample, carrier, vec![(1521, carrier)], false);
            // A tone 10 kHz above the carrier.
            let tone = |n: usize| {
                let phase = std::f64::consts::TAU * 10_000.0 * n as f64 / fs;
                ComplexSample { re: 0.5 * phase.cos() as RealSample, im: 0.5 * phase.sin() as RealSample }
            };
            let samples = |b: usize| (b * block..(b + 1) * block).map(tone).collect::<Vec<_>>();
            // A gap in the blocks must not end up inside one snapshot.
            m.observe(&samples(0), &[], 0);
            for b in 7..10 {
                m.observe(&samples(b), &[], b as fcfb::BlockCount);
            }
            let (mut visual, mut quality) = (0, 0);
            while let Some(event) = source.try_recv() {
                match event {
                    TelemetryEvent::TxVisual { spectrum_db_tenths, constellation_iq, .. } => {
                        visual += 1;
                        let peak = (0..spectrum_db_tenths.len()).max_by_key(|&i| spectrum_db_tenths[i]).unwrap();
                        let hz = (peak as f64 - 256.0) * fs / 512.0;
                        assert!((hz - 10_000.0).abs() <= fs / 512.0, "{fs} Hz: tone seen at {hz} Hz");
                        // A clean tone falls off by far more than 60 dB; a seam would fill the floor.
                        assert!(spectrum_db_tenths[peak] - spectrum_db_tenths[0] > 600, "{fs} Hz: a gap inside the snapshot");
                        assert!(!constellation_iq.is_empty());
                    }
                    TelemetryEvent::TxQuality { .. } => quality += 1,
                    _ => {}
                }
            }
            assert_eq!((visual, quality), (1, 1), "{fs} Hz, blocks of {block} samples");
        }
    }

    /// With the switch off the monitor runs no burst measurement at all (no thread, the TX
    /// path is asked for samples only when the snapshot readings are due, as before).
    #[test]
    fn the_etsi_measurement_is_off_unless_switched_on() {
        let mut planner = FftPlanner::new();
        let (sink, _rx) = crate::net_telemetry::channel::telemetry_channel();
        let mut m = TxSignalMonitor::new(&mut planner, sink, 600_000.0, 438_025_000.0, vec![(1521, 438_025_000.0)], false);
        assert!(m.burst.is_none());
        m.next_visual_emit = std::time::Instant::now() + std::time::Duration::from_secs(60);
        m.next_quality_emit = m.next_visual_emit;
        assert!(!m.should_emit());
        m.set_etsi(true);
        assert!(m.burst.is_some());
        assert!(m.should_emit(), "a burst is due at once");
        m.set_etsi(false);
        assert!(m.burst.is_none());
        assert!(!m.should_emit());
    }

    fn soapy() -> CfgSoapySdr {
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../../example_config/config.toml")).unwrap();
        cfg.phy_io.soapysdr.unwrap()
    }

    #[test]
    fn readback_must_cover_both_sides_of_the_radio() {
        let phy = PhyConfig {
            bs_ul_frequencies: &[433_000_000.0],
            bs_dl_frequencies: &[438_000_000.0],
            ..Default::default()
        };
        let centers = Centers { rx: 432_980_000.0, tx: 438_000_000.0 };
        assert!(centers.checked(&phy, 600e3, 600e3).is_ok());
        let wrong_rx = Centers { rx: 432_710_000.0, ..centers };
        let wrong_tx = Centers { tx: 438_290_000.0, ..centers };
        assert!(wrong_rx.checked(&phy, 600e3, 600e3).unwrap_err().contains("uplink"));
        assert!(wrong_tx.checked(&phy, 600e3, 600e3).unwrap_err().contains("downlink"));
    }

    #[test]
    fn center_only_changes_also_retune_the_sdr() {
        let old = soapy();
        let mut new = old.clone();
        new.rx_center_freq = Some(old.ul_freq + 500.0);
        assert!(sdr_changes(&old, &new).retune);
        new.rx_center_freq = old.rx_center_freq;
        new.tx_center_freq = Some(old.dl_freq - 500.0);
        assert!(sdr_changes(&old, &new).retune);
    }

    #[test]
    fn only_changed_gains_and_antennas_are_set() {
        let mut old = soapy();
        old.rx_gains.insert("LNA".into(), 20.0);
        old.rx_gains.insert("PGA".into(), 10.0);
        old.tx_ant = Some("BAND1".into());
        assert_eq!(sdr_changes(&old, &old), SdrChanges::default());
        let mut new = old.clone();
        new.rx_gains.insert("LNA".into(), 25.0);
        new.tx_gains.insert("PAD".into(), 40.0);
        new.rx_ant = Some("LNAW".into());
        new.ppm_err += 0.5;
        let c = sdr_changes(&old, &new);
        assert_eq!(c.rx_gains, vec![("LNA".to_string(), 25.0)], "PGA unchanged is not set again");
        assert_eq!(c.tx_gains, vec![("PAD".to_string(), 40.0)]);
        assert_eq!((c.rx_ant.as_deref(), c.tx_ant.as_deref()), (Some("LNAW"), None));
        assert!(c.retune);
    }

    #[test]
    fn a_ppm_change_moves_every_carrier_frequency() {
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../../example_config/config.toml")).unwrap();
        let mut s = cfg.phy_io.soapysdr.clone().unwrap();
        let (_, dl0, ul0) = carrier_frequencies(&cfg, &s, &[]);
        s.ppm_err += 2.0;
        let (_, dl1, ul1) = carrier_frequencies(&cfg, &s, &[]);
        assert!(dl0.iter().zip(&dl1).all(|(a, b)| (b - a).abs() > 100.0), "{dl0:?} {dl1:?}");
        assert!(ul0.iter().zip(&ul1).all(|(a, b)| (b - a).abs() > 100.0));
    }
}
