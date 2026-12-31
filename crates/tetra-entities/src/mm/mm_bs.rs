use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use crate::mm::components::recovery_cache::{RecoveryCache, TerminalRecord};
use crate::mm::components::visitors::{GroupForm, Visitors};
use crate::net_control::{ControlCommand, ControlEndpoint};
use crate::net_telemetry::{TelemetryEvent, channel::TelemetrySink, events::RadioStateInfo};
use crate::{MessageQueue, TetraEntityTrait, net_brew};
use tetra_config::bluestation::{Mni, RadioClass, SharedConfig};
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::tx_receipt::{TxReporter, TxState};
use tetra_core::{BitBuffer, Layer2Service, Sap, TdmaTime, TetraAddress, unimplemented_log};
use tetra_saps::control::brew::{BrewSubscriberAction, MmSubscriberUpdate};
use tetra_saps::control::call_control::CallControl;
use tetra_saps::lmm::LmmMleUnitdataReq;
use tetra_saps::{SapMsg, SapMsgInner};

use crate::mm::components::client_state::{ClientMgrErr, MmClientMgr, MmClientState};
use crate::mm::components::not_supported::make_ul_mm_pdu_function_not_supported;
use tetra_pdus::mm::pdus::ck_change::{ChangeTime, DCkChangeDemand, KeyChange};
use tetra_pdus::cmce::ss_dgna::enums::results::GroupIdentityAttachmentMode;
use tetra_pdus::mm::enums::energy_saving_mode::EnergySavingMode;
use tetra_pdus::mm::enums::location_update_type::LocationUpdateType;
use tetra_pdus::mm::enums::mm_pdu_type_ul::MmPduTypeUl;
use tetra_pdus::mm::enums::reject_cause::RejectCause;
use tetra_pdus::mm::enums::status_downlink::StatusDownlink;
use tetra_pdus::mm::enums::status_uplink::StatusUplink;
use tetra_pdus::mm::fields::energy_saving_information::EnergySavingInformation;
use tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters;
use tetra_pdus::mm::fields::group_identity_attachment::GroupIdentityAttachment;
use tetra_pdus::mm::fields::group_identity_downlink::GroupIdentityDownlink;
use tetra_pdus::mm::fields::group_identity_location_accept::GroupIdentityLocationAccept;
use tetra_pdus::mm::fields::group_identity_uplink::GroupIdentityUplink;
use tetra_pdus::mm::pdus::d_attach_detach_group_identity::DAttachDetachGroupIdentity;
use tetra_pdus::mm::pdus::d_attach_detach_group_identity_acknowledgement::DAttachDetachGroupIdentityAcknowledgement;
use tetra_pdus::mm::pdus::d_location_update_accept::DLocationUpdateAccept;
use tetra_pdus::mm::pdus::d_location_update_command::DLocationUpdateCommand;
use tetra_pdus::mm::pdus::d_location_update_proceeding::DLocationUpdateProceeding;
use tetra_pdus::mm::pdus::d_location_update_reject::DLocationUpdateReject;
use tetra_pdus::mm::pdus::d_mm_status::DMmStatus;
use tetra_pdus::mm::pdus::u_attach_detach_group_identity::UAttachDetachGroupIdentity;
use tetra_pdus::mm::pdus::u_attach_detach_group_identity_acknowledgement::UAttachDetachGroupIdentityAcknowledgement;
use tetra_pdus::mm::pdus::u_itsi_detach::UItsiDetach;
use tetra_pdus::mm::pdus::u_location_update_demand::ULocationUpdateDemand;
use tetra_pdus::mm::pdus::disable::{UDisableStatus, d_disable_subscription, d_enable_subscription};
use tetra_pdus::mm::pdus::u_mm_status::UMmStatus;
use tetra_pdus::mm::pdus::u_tei_provide::UTeiProvide;
use std::time::{Duration, Instant};
use tetra_config::bluestation::sec_security::AuthenticationMode;
use tetra_pdus::mm::enums::authentication_reject_reason::AuthenticationRejectReason;
use tetra_pdus::mm::enums::authentication_sub_type::AuthenticationSubType;
use tetra_pdus::mm::enums::otar_sub_type::{OtarRejectReason, OtarSubType, ProvisionResult};
use tetra_pdus::mm::pdus::authentication::{
    DAuthenticationDemand, DAuthenticationReject, DAuthenticationResponse, DAuthenticationResult, UAuthenticationDemand,
    UAuthenticationReject, UAuthenticationResponse, UAuthenticationResult, peek_sub_type,
};
use tetra_pdus::mm::pdus::otar_sck::{self, DOtarSckProvide, DOtarSckReject, OtarSessionKey, SckKeyAndIdentifier, UOtarSckDemand, UOtarSckResult};
use tetra_security::auth::{MsChallenge, answer_ms_challenge, derive_dck, random_nonce};
use tetra_security::keys::{AuthKey, CipherKey as SecCipherKey};
use tetra_pdus::mm::pdus::otar_cck::{AuthenticationDownlink, CckInformation, CckLocations, DOtarCckProvide, UOtarCckDemand, UOtarCckResult};
use tetra_security::taa1::{ta41, ta51};

/// Group identity detachment downlink "Temporary 1 detachment" (TS 100 392-2 table 16.52).
const GROUP_DETACHMENT_TEMPORARY_1: u8 = 1;
/// How long a radio that a missed check marked unavailable is still asked to register, so a
/// radio back from a short coverage gap is found again without transmitting first.
const UNAVAILABLE_RETRY_WINDOW: Duration = Duration::from_secs(600);

/// A challenge in flight (EN 300 392-7 clause 4.1.2).
struct PendingAuth {
    challenge: MsChallenge,
    dck2: Option<[u8; 10]>,
    /// L2 handle the challenge went out on.
    handle: u32,
    /// The U-LOCATION UPDATE DEMAND that is waiting for the result, if the challenge was part
    /// of a registration.
    held: Option<SapMsg>,
    started: Instant,
}

struct PendingAuthResult {
    uplink_ack: bool,
    dck: SecCipherKey,
    held: Option<SapMsg>,
    started: Instant,
}

struct PendingOtar {
    sckn: u8,
    sck_vn: u16,
    started: Instant,
}

/// Ciphering change waiting for the LLC acknowledgement of D-LOCATION-UPDATE-ACCEPT.
struct PendingCiphering {
    /// The exact authenticated key sealed into this registration, not a later exchange.
    dck: Option<SecCipherKey>,
    ciphering: Option<CipheringParameters>,
    reporter: TxReporter,
    /// True while a SwMI-requested group report must finish before ciphering changes.
    awaiting_group_report: bool,
    started: Instant,
}

/// T354: how long the infrastructure waits for the radio's authentication response.
const T354: Duration = Duration::from_secs(30);
/// How long a successful authentication stays valid for the held registration to go through.
const AUTH_PASS_GRACE: Duration = Duration::from_secs(5);
/// After a registration authenticated, a further location update that arrives encrypted under the
/// key just agreed is accepted without a new challenge for this long (one T354). Radios (seen on
/// Motorola) follow an accepted demand location update at once with their own roaming update and
/// ignore a second challenge; the held update was then never answered.
const REAUTH_HOLDOFF_ENCRYPTED: Duration = T354;

/// How long a radio ciphered by SwMI initiative has to send its first encrypted uplink PDU before
/// MM concludes it holds no usable SCK and returns it to clear.
const INFRA_CIPHER_CONFIRM: Duration = Duration::from_secs(20);
/// How long to wait for U-OTAR SCK RESULT after an individually addressed provide.
const T_OTAR_RESULT: Duration = Duration::from_secs(30);
fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A security class or key change saved at run time is committed to the cell's config this many
/// slots after it took effect on the downlink (the uplink follows two slots later, EN 300 392-7
/// clause 4.5.5.4; until the commit UMAC runs the new settings from their slot on).
pub(crate) const AIR_CHANGE_COMMIT_SLOTS: i32 = 8;

/// The slot of a key change at time `at_ms`, seen from `ts` at `now_ms`: the first slot of the
/// multiframe that starts at or after that time (a past time: the next multiframe, "immediate" in
/// EN 300 392-7 clause 4.5.5.6). One slot is 255/18 ms (TS 100 392-2 clause 7).
pub(crate) fn sck_change_slot(ts: TdmaTime, at_ms: u64, now_ms: u64) -> TdmaTime {
    let slots = (at_ms.saturating_sub(now_ms) * 18).div_ceil(255).min(i32::MAX as u64 / 2) as i32;
    let t = ts.add_timeslots(slots.max(1));
    let into_mf = t.to_int().rem_euclid(4 * 18);
    if into_mf == 0 { t } else { t.add_timeslots(4 * 18 - into_mf) }
}
/// Maximum time to retain a location-update ciphering transition without an LLC ACK.
const CIPHERING_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// ETSI EN 300 392-2 §16.10.27a:
/// Group report response value 0 means complete; value 1 is reserved.
fn group_report_response_is_complete(len: usize, data: u128) -> bool {
    // This is a one-bit IE. Never treat a malformed multi-bit zero value as a
    // valid completion: that could activate pending air-interface ciphering.
    len == 1 && data == 0
}


pub struct MmBs {
    config: SharedConfig,
    telemetry: Option<TelemetrySink>,
    control: Option<ControlEndpoint>,
    client_mgr: MmClientMgr,
    registration_checks_rf_ready: bool,
    registration_command_last_frame: Option<i32>,
    registration_check_last_tick: Option<Instant>,
    /// Live reload of the location area: config generation and LA last seen, the radios still
    /// to be asked to register in the new LA, and the frame of the last such command.
    la_generation: u64,
    la_current: u16,
    la_change_pending: VecDeque<u32>,
    la_change_last_frame: Option<i32>,
    /// The cell identity (colour code, MCC, MNC) the registrations belong to.
    /// `None` once the cell is retired by a live reload.
    cell_identity: Option<tetra_config::bluestation::CellIdentity>,
    registration_probe_receipts: HashMap<u32, tetra_core::tx_receipt::TxReporter>,
    /// When a missed check marked a radio unavailable. It is still asked for
    /// `UNAVAILABLE_RETRY_WINDOW` after that, see `drive_registration_checks`.
    presence_dropped_at: HashMap<u32, Instant>,
    radio_snapshots_enabled: bool,
    radio_snapshot_config_generation: u64,
    radio_snapshot_generation: u64,
    radio_snapshot_last_emit: Option<Instant>,
    radio_snapshot_dirty: bool,

    // ── Air-interface security (EN 300 392-7) ──────────────────────────────────────────────
    /// Radios we have challenged and are waiting on (U-AUTHENTICATION RESPONSE / RESULT).
    auth_pending: HashMap<u32, PendingAuth>,
    /// Radios that just passed, so the replayed registration is not challenged again.
    auth_passed: HashMap<u32, Instant>,
    /// When each radio last completed authentication as part of a registration.
    registration_authenticated: HashMap<u32, Instant>,
    /// Radios whose held registration was just authenticated: their accept carries R1 in the
    /// Authentication downlink (EN 300 392-7 clause A.7.1), whatever the security class.
    r1_for_accept: HashMap<u32, Instant>,
    /// Newly authenticated DCKs; published to MAC only at the acknowledgement boundary.
    dck: HashMap<u32, SecCipherKey>,
    auth_result_pending: HashMap<u32, PendingAuthResult>,
    auth_ack_pending: HashMap<u32, (PendingAuthResult, TxReporter)>,
    cck_pending: HashMap<u32, Instant>,
    /// SCK deliveries awaiting the radio's U-OTAR SCK RESULT.
    otar_pending: HashMap<u32, PendingOtar>,
    /// Ciphering changes awaiting the LLC ACK of D-LOCATION-UPDATE-ACCEPT.
    pending_ciphering: HashMap<u32, PendingCiphering>,
    /// Transport mode of the current registration, independent of the old active DCK.
    registration_encryption: HashMap<u32, bool>,
    /// Radios whose pending accept ciphers them by SwMI initiative (they registered with cipher
    /// control off); moved to `infra_cipher_watch` when that ciphering is activated.
    infra_cipher_pending: HashSet<u32>,
    /// SwMI-initiated ciphering activated at this instant and not yet confirmed by an encrypted
    /// uplink PDU; dropped back to clear after `INFRA_CIPHER_CONFIRM`.
    infra_cipher_watch: HashMap<u32, Instant>,
    /// Radios that did not take up SwMI-initiated ciphering: left clear until their next ITSI
    /// attach, so a keyless radio is not pushed into the dark again every registration.
    infra_cipher_declined: HashSet<u32>,

    // â”€â”€ Restart recovery â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    /// On-disk cache of known terminals. `Some` only after `init_recovery` runs (i.e. when the
    /// `[recovery]` section is enabled); `None` means recovery is off and all the hooks below are
    /// no-ops.
    recovery: Option<RecoveryCache>,
    /// ISSIs loaded from the cache still awaiting re-registration, replayed round-robin.
    recovery_pending: VecDeque<u32>,
    /// Per-ISSI count of D-LOCATION-UPDATE-COMMANDs sent during the startup sweep.
    recovery_attempts: HashMap<u32, u32>,
    /// Monotonic frame index of the last replay batch, so we emit at most `replay_per_frame`
    /// COMMANDs per TDMA frame rather than on every tick.
    recovery_last_frame: Option<i32>,
    /// Reactive recovery: per-ISSI timestamp of the last D-LOCATION-UPDATE-COMMAND keyed in
    /// response to an *unknown* radio transmitting on the uplink. Rate-limits re-keying the same
    /// ghost while it re-registers (see `maybe_reactive_recovery`). Independent of `recovery`
    /// above â€” populated even when the proactive cache is disabled.
    reactive_recovery_cooldown: HashMap<u32, std::time::Instant>,
    /// Radios seen on the uplink without a current registration, and the timeslots left until
    /// reactive recovery looks at them (see `note_unregistered_uplink`).
    reactive_recovery_settling: HashMap<u32, u8>,
    /// Per-ISSI timestamp of the last SwMI-initiated group report request (ETSI EN 300 392-2
    /// §16.8.3) after a U-ATTACH overflowed the single-PDU ACK cap. Prevents re-request loops
    /// while the MS is expected to multipacket (detach-all + amendments). Cleared on
    /// group-report-complete or after [`GROUP_REPORT_REQUEST_COOLDOWN`].
    group_report_requested_at: HashMap<u32, std::time::Instant>,
    /// Group reports that must finish before a negotiated ciphering transition is committed.
    group_report_in_flight: HashMap<u32, Instant>,
    /// Radios that sent a group change while they had no current registration. The registration
    /// the station asks for overrides that request (TS 100 392-2 clause 16.8.6), so the groups
    /// are fetched once it has completed, see `request_registration_for_group_update`.
    group_change_owed: HashMap<u32, Instant>,
    /// Groups discarded by the ACK-size cap, kept until the MS finishes multipacket attach or
    /// we fall back to a SwMI D-ATTACH of the remainder (MXP600 often re-sends the full list
    /// in a PDU that exceeds the uplink and fails to parse).
    attach_overflow_remainder: HashMap<u32, Vec<GroupIdentityUplink>>,
    /// Radios of other networks registered here by migration, keyed by their (V)ASSI
    /// (Multi Network, clause 16.4.1.1 b)).
    visitors: Visitors,
}

/// How a migrating location update (clause 16.4.1.1 b) or c)) is handled.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Migration {
    /// Multi Network off, `[cell_info] migration` off, no MNI, or a network not accepted here.
    Refused,
    /// Case c): a radio of this network coming back.
    Home,
    /// Case b): a radio of another accepted network.
    Visitor(Mni),
}

/// Safety cap on `reactive_recovery_cooldown` so a churn of distinct unknown ISSIs can't grow it
/// without bound; lapsed entries are pruned once this many are held.
const REACTIVE_RECOVERY_COOLDOWN_CAP: usize = 4096;
/// Timeslots between an uplink burst from a radio without a current registration and the
/// reactive D-LOCATION UPDATE COMMAND: four TDMA frames. The burst is usually the radio's own
/// registration, or the first fragment of it, and the rest arrives in the slot granted for the
/// next frame; the command is only for a radio that sent something else.
const REACTIVE_RECOVERY_SETTLE_TIMESLOTS: u8 = 16;
/// How long a group change that arrived from a radio without a current registration stays
/// owed: its registration has to complete within this time for the groups to be fetched.
const GROUP_CHANGE_OWED_WINDOW: Duration = Duration::from_secs(60);

/// Do not re-issue a SwMI group report request for the same ISSI within this window while a
/// multipacket attach cycle may still be in flight.
const GROUP_REPORT_REQUEST_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

impl MmBs {
    pub fn new(config: SharedConfig, telemetry: Option<TelemetrySink>, control: Option<ControlEndpoint>) -> Self {
        let radio_snapshots_enabled = config.config().telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
        let mut client_mgr = MmClientMgr::new(telemetry.clone());
        let cell_id = config.config().cell_id.0;
        {
            let cfg = config.config();
            let sec = &cfg.security;
            client_mgr.set_limits(sec.max_registered_clients, sec.registration_rate_limit_per_min);
            // State the effective posture in the operator log. There is no way to read it off the
            // TOML alone (an empty issi_whitelist means "open" under the legacy default), and the
            // air interface is unauthenticated regardless — so say both, once, unmissably.
            tracing::warn!(
                "MM: access control posture: {} | authentication: {}",
                sec.access_control_posture(),
                sec.authentication_posture()
            );
            tracing::warn!("MM: air interface encryption: {}", crate::aie::posture(&cfg));
            if sec.honour_unauthenticated_detach {
                tracing::warn!(
                    "MM: honouring unauthenticated U-ITSI-DETACH / migration teardown (only from an ISSI registered on the same link) — set [security] honour_unauthenticated_detach = false to refuse it entirely"
                );
            }
        }
        let (la_generation, la_current) = (config.config_generation(), config.config().cell.location_area);
        let cell_identity = config.live_identity();
        Self {
            config,
            telemetry,
            control,
            client_mgr,
            registration_checks_rf_ready: false,
            registration_command_last_frame: None,
            registration_check_last_tick: None,
            la_generation,
            la_current,
            cell_identity,
            la_change_pending: VecDeque::new(),
            la_change_last_frame: None,
            registration_probe_receipts: HashMap::new(),
            presence_dropped_at: HashMap::new(),
            radio_snapshots_enabled,
            radio_snapshot_config_generation: la_generation,
            radio_snapshot_generation: 0,
            radio_snapshot_last_emit: None,
            radio_snapshot_dirty: false,
            auth_pending: HashMap::new(),
            auth_passed: HashMap::new(),
            registration_authenticated: HashMap::new(),
            r1_for_accept: HashMap::new(),
            dck: HashMap::new(),
            auth_result_pending: HashMap::new(),
            auth_ack_pending: HashMap::new(),
            cck_pending: HashMap::new(),
            otar_pending: HashMap::new(),
            pending_ciphering: HashMap::new(),
            registration_encryption: HashMap::new(),
            infra_cipher_pending: HashSet::new(),
            infra_cipher_watch: HashMap::new(),
            infra_cipher_declined: HashSet::new(),
            recovery: None,
            recovery_pending: VecDeque::new(),
            recovery_attempts: HashMap::new(),
            recovery_last_frame: None,
            reactive_recovery_cooldown: HashMap::new(),
            reactive_recovery_settling: HashMap::new(),
            group_report_requested_at: HashMap::new(),
            group_report_in_flight: HashMap::new(),
            group_change_owed: HashMap::new(),
            attach_overflow_remainder: HashMap::new(),
            visitors: Visitors::new(cell_id),
        }
    }

    /// Initialise restart recovery from the resolved cache path. Called once at startup from the
    /// binary, only when `[recovery] enabled = true`. Loads the persisted terminals, restores them
    /// into the client registry as "known but Detached" (so the coverage-return re-affiliation can
    /// fire when they answer), and seeds the replay queue. Emits no SAP messages â€” terminals are
    /// re-affiliated to CMCE/Brew only when they actually re-register. Honours the current ISSI
    /// whitelist and the optional `[recovery] issi_allowlist`.
    pub fn init_recovery(&mut self, cache_path: PathBuf) {
        let rec_cfg = self.config.config().recovery.clone();
        let debounce = std::time::Duration::from_secs(rec_cfg.debounce_secs);
        let cache = RecoveryCache::new(cache_path, debounce);
        let records = cache.load();

        let mut restored = 0usize;
        let mut skipped = 0usize;
        for rec in records.into_iter().take(rec_cfg.max_cached_issis as usize) {
            // Honour both the access-control whitelist and the optional recovery allowlist.
            let whitelisted = self.config.config().security.is_issi_allowed(rec.issi);
            let in_allowlist = rec_cfg.issi_allowlist.is_empty() || rec_cfg.issi_allowlist.contains(&rec.issi);
            if !whitelisted || !in_allowlist {
                skipped += 1;
                continue;
            }
            let esm = EnergySavingMode::try_from(rec.energy_saving_mode as u64).unwrap_or(EnergySavingMode::StayAlive);
            self.client_mgr.restore_client(rec.issi, &rec.groups, esm);
            {
                let mut state = self.config.state_write();
                for group in rec.dgna_groups {
                    // The recovery cache is on-disk and may be stale or corrupt. Validate each
                    // persisted DGNA group before it re-enters the registry: an out-of-range GSSI
                    // would later panic the 24-bit SS-DGNA PDU serializer, and an out-of-range
                    // attachment mode would be silently coerced to a different mode. Skip bad entries.
                    if group.gssi == 0 || group.gssi > 0xFF_FFFF {
                        tracing::warn!(
                            "MM: skipping restored DGNA group with out-of-range GSSI {} for ISSI {}",
                            group.gssi,
                            rec.issi
                        );
                        continue;
                    }
                    if GroupIdentityAttachmentMode::try_from(group.attachment_mode as u64).is_err() {
                        tracing::warn!(
                            "MM: skipping restored DGNA group GSSI {} for ISSI {} with invalid attachment mode {}",
                            group.gssi,
                            rec.issi,
                            group.attachment_mode
                        );
                        continue;
                    }
                    state
                        .subscribers
                        .remember_dgna_group(rec.issi, group.gssi, group.mnemonic, group.attachment_mode);
                }
            }
            self.recovery_pending.push_back(rec.issi);
            self.recovery_attempts.insert(rec.issi, 0);
            restored += 1;
        }

        tracing::info!(
            "MM: restart recovery initialised â€” {} terminal(s) restored from cache ({} skipped by whitelist/allowlist); replaying D-LOCATION-UPDATE-COMMAND",
            restored,
            skipped
        );
        self.recovery = Some(cache);
    }

    /// Apply the negotiated ciphering state after the location-update accept was acknowledged.
    fn apply_ciphering_state(&mut self, issi: u32, ciphering: Option<CipheringParameters>, dck: Option<&SecCipherKey>) {
        if ciphering.is_some_and(|c| c.class3) {
            let Some(dck) = dck else {
                tracing::error!("MM: refusing SC3 activation for ISSI {} without authenticated DCK", issi);
                return;
            };
            self.config.state_write().sc3_dcks.insert(issi, tetra_config::bluestation::CipherKey(dck.0));
            self.sc3_phase(issi, "active");
        } else {
            self.config.state_write().sc3_dcks.remove(&issi);
        }
        let _ = self.client_mgr.set_client_ciphering(issi, ciphering);
        self.radio_snapshot_dirty = true;
        self.config
            .state_write()
            .subscribers
            .set_encrypted(issi, ciphering.is_some());
        // SwMI-initiated ciphering just went live: give the radio INFRA_CIPHER_CONFIRM to show an
        // encrypted uplink PDU, or it goes back to clear (see process_pending_ciphering).
        if ciphering.is_some() && self.infra_cipher_pending.remove(&issi) {
            self.config.state_write().subscribers.set_encrypting_seen(issi, false);
            self.infra_cipher_watch.insert(issi, Instant::now());
        } else if ciphering.is_none() {
            self.infra_cipher_watch.remove(&issi);
        }

        match ciphering {
            Some(params) => tracing::info!(
                "MM: ISSI {} ciphering activated after the required LLC ACK ({})",
                issi,
                params
            ),
            None => tracing::info!(
                "MM: ISSI {} clear mode activated after the required LLC ACK",
                issi
            ),
        }
    }

    /// Track a new location-update accept, superseding any previous unacknowledged accept.
    fn replace_pending_ciphering(
        &mut self,
        issi: u32,
        ciphering: Option<CipheringParameters>,
        reporter: TxReporter,
    ) {
        if let Some(previous) = self.pending_ciphering.remove(&issi) {
            if previous.reporter.is_acknowledged() && !previous.awaiting_group_report && previous.started.elapsed() < CIPHERING_ACK_TIMEOUT {
                // The previous transition is complete; preserve its ACK before replacing it.
                self.apply_ciphering_state(issi, previous.ciphering, previous.dck.as_ref());
            } else {
                tracing::debug!(
                    "MM: ISSI {} superseding pending ciphering transition (awaiting group report: {}, TX state: {:?})",
                    issi,
                    previous.awaiting_group_report,
                    previous.reporter.get_state()
                );
            }
        }

        self.pending_ciphering.insert(
            issi,
            PendingCiphering {
                dck: self.dck.get(&issi).cloned(),
                ciphering,
                reporter,
                // SC3 switches DCK at the acknowledged authentication result, not
                // at a later group-report exchange (EN 300 392-7, 4.5.5.1).
                // Otherwise encrypted group reports need the very DCK they block.
                awaiting_group_report: ciphering.is_none()
                    && self.group_report_in_flight.contains_key(&issi),
                started: Instant::now(),
            },
        );
    }

    /// An SC3 accept carries R1 (Authentication downlink) and with it the DCK switch. "The new
    /// DCK shall be considered valid after the last repeat of the PDU containing the result R1"
    /// (EN 300 392-7 clause 4.5.5.1): a radio that took the accept but whose LLC ACK was lost
    /// already runs the new DCK, so the station follows once LLC has spent its repeats.
    fn r1_accept_repeats_spent(pending: &PendingCiphering) -> bool {
        pending.ciphering.is_some_and(|c| c.class3)
            && pending.dck.is_some()
            && pending.reporter.get_state() == TxState::Lost
    }

    /// Commit acknowledged ciphering changes and discard stale ones without changing state.
    fn process_pending_ciphering(&mut self) {
        let mut acknowledged = Vec::new();
        let mut expired = Vec::new();

        for (&issi, pending) in &self.pending_ciphering {
            let done = pending.reporter.is_acknowledged() || Self::r1_accept_repeats_spent(pending);
            if done && !pending.awaiting_group_report && pending.started.elapsed() < CIPHERING_ACK_TIMEOUT {
                acknowledged.push(issi);
            } else if pending.started.elapsed() >= CIPHERING_ACK_TIMEOUT {
                expired.push(issi);
            }
        }

        for issi in acknowledged {
            self.registration_encryption.remove(&issi);
            if let Some(pending) = self.pending_ciphering.remove(&issi) {
                if !pending.reporter.is_acknowledged() {
                    tracing::warn!(
                        "MM: ISSI {} sent no LLC ACK for the D-LOCATION UPDATE ACCEPT carrying R1; switching to the new DCK after its last repeat (EN 300 392-7 clause 4.5.5.1)",
                        issi
                    );
                }
                self.apply_ciphering_state(issi, pending.ciphering, pending.dck.as_ref());
            }
        }

        for issi in expired {
            self.registration_encryption.remove(&issi);
            self.sc3_phase(issi, "timeout");
            self.group_report_in_flight.remove(&issi);
            if let Some(pending) = self.pending_ciphering.remove(&issi) {
                tracing::warn!(
                    "MM: ISSI {} pending ciphering transition did not receive its required LLC ACK / group-report completion within {:?} (TX state: {:?}); keeping previous ciphering state",
                    issi,
                    CIPHERING_ACK_TIMEOUT,
                    pending.reporter.get_state()
                );
            }
        }
        self.group_report_in_flight.retain(|_, started| started.elapsed() < CIPHERING_ACK_TIMEOUT);

        // SwMI-initiated ciphering: confirmed by the first encrypted uplink PDU, otherwise the
        // radio evidently has no usable key and is returned to clear so it is not left deaf.
        let mut confirmed = Vec::new();
        let mut declined = Vec::new();
        for (&issi, started) in &self.infra_cipher_watch {
            if self.config.state_read().subscribers.encrypting_seen(issi) {
                confirmed.push(issi);
            } else if started.elapsed() >= INFRA_CIPHER_CONFIRM {
                declined.push(issi);
            }
        }
        for issi in confirmed {
            self.infra_cipher_watch.remove(&issi);
            tracing::info!("MM: ISSI {} took up SwMI-initiated ciphering (encrypted uplink seen)", issi);
        }
        for issi in declined {
            self.infra_cipher_watch.remove(&issi);
            self.infra_cipher_declined.insert(issi);
            tracing::warn!(
                "MM: ISSI {} sent nothing encrypted within {:?} of SwMI-initiated ciphering — it has no usable SCK; back to clear until its next ITSI attach",
                issi,
                INFRA_CIPHER_CONFIRM
            );
            self.apply_ciphering_state(issi, None, None);
        }
    }

    /// Mark the recovery cache dirty (a flush is debounced from tick_start). No-op when recovery
    /// is disabled.
    fn recovery_mark_dirty(&mut self) {
        if let Some(cache) = &mut self.recovery {
            cache.mark_dirty();
        }
    }

    /// Stop replaying to an ISSI that has (re-)registered. Called from the location-update path.
    fn recovery_confirm(&mut self, issi: u32) {
        // Clear any reactive-recovery cooldown first: the radio answered, so a future re-drop of
        // this ISSI should be re-keyable immediately. Done before the proactive early-return so it
        // runs even when the boot-time cache replay is disabled (reactive is independent).
        self.reactive_recovery_cooldown.remove(&issi);
        if self.recovery.is_none() {
            return;
        }
        let was_pending = self.recovery_attempts.remove(&issi).is_some();
        self.recovery_pending.retain(|&i| i != issi);
        if was_pending {
            tracing::info!("MM: restart recovery â€” ISSI {} re-registered, stopping replay", issi);
        }
    }

    /// Per-tick startup replay: emit up to `replay_per_frame` D-LOCATION-UPDATE-COMMANDs per TDMA
    /// frame to terminals still awaiting re-registration, round-robin, giving up on a terminal
    /// after `max_replay_attempts` (e.g. one powered off mid-outage). Goes inert when the queue
    /// drains.
    fn drive_recovery_replay(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        if self.recovery.is_none() || self.recovery_pending.is_empty() {
            return;
        }
        // Monotonic frame index â€” emit at most one batch per frame.
        let frame = ts.to_int() / 4;
        if self.recovery_last_frame == Some(frame) {
            return;
        }
        self.recovery_last_frame = Some(frame);

        let rec_cfg = self.config.config().recovery.clone();
        // Emit at most `replay_per_frame` COMMANDs per frame, but never re-key the same radio
        // twice in one frame: bound the pops to the number of distinct pending entries, so a
        // queue shorter than replay_per_frame doesn't double-send (which would also burn that
        // ISSI's attempt budget faster than configured).
        let budget = (rec_cfg.replay_per_frame as usize).min(self.recovery_pending.len());
        let mut processed = 0usize;
        while processed < budget {
            let Some(issi) = self.recovery_pending.pop_front() else {
                break;
            };
            processed += 1;
            // Already confirmed (no longer tracked) â€” drop it from the queue.
            let Some(&attempts) = self.recovery_attempts.get(&issi) else {
                continue;
            };
            if attempts >= rec_cfg.max_replay_attempts {
                tracing::info!(
                    "MM: restart recovery â€” giving up on ISSI {} after {} unanswered COMMANDs",
                    issi,
                    attempts
                );
                self.recovery_attempts.remove(&issi);
                continue;
            }
            // handle = 0: addressed by ISSI on the MCCH (see send_d_location_update_command).
            self.send_d_location_update_command(queue, issi, 0);
            self.recovery_attempts.insert(issi, attempts + 1);
            self.recovery_pending.push_back(issi); // round-robin until it answers or we give up
        }
    }

    /// Debounced flush of the recovery cache. Takes the cache out of `self` so the snapshot
    /// closure can borrow `self.client_mgr` without a borrow conflict, then restores it.
    fn recovery_maybe_flush(&mut self) {
        let Some(mut cache) = self.recovery.take() else {
            return;
        };
        cache.maybe_flush(|| {
            let state = self.config.state_read();
            self.client_mgr
                .snapshot_for_recovery()
                .into_iter()
                // A (V)ASSI is gone with the process: the radio has to migrate again.
                .filter(|(issi, _, _)| !self.visitors.is_visitor(*issi))
                .map(|(issi, groups, esm)| TerminalRecord {
                    issi,
                    groups,
                    dgna_groups: state.subscribers.dgna_groups_of(issi),
                    energy_saving_mode: esm.into_raw() as u8,
                })
                .collect()
        });
        self.recovery = Some(cache);
    }

    /// Reactive restart recovery. Called on every uplink RSSI sample (`MsRssiUpdate`), i.e. for
    /// every random-access / PTT / SDS burst MM sees. If the transmitting ISSI is *unknown* to the
    /// client registry â€” the tell-tale of a radio still RF-camped on the cell but whose MM record
    /// was lost to a restart â€” key it a single D-LOCATION-UPDATE-COMMAND (ETSI EN 300 392-2
    /// Â§16.4.4) to force an immediate re-registration with a group report. The existing
    /// location-update path then re-affiliates it to CMCE/Brew and reports it to the dashboard, so
    /// the next PTT succeeds â€” no manual DMO/TMO toggle, no wait for the periodic T351.
    ///
    /// This is the catch-all companion to the proactive boot sweep (`drive_recovery_replay`): it
    /// needs no persisted cache, fires only in response to a demonstrably present + active radio,
    /// and so covers the cases the cache misses (radio absent from the cache, or the sweep already
    /// gave up on it). Rate-limited per ISSI; gated by the access whitelist and the optional
    /// `[recovery] issi_allowlist`; on by default (`[recovery] reactive_enabled`).
    /// An uplink burst from `issi` was received. A radio without a current registration is
    /// looked at by reactive recovery once its message has had time to arrive in full: a radio
    /// that is switching on sends its registration in two fragments, and a D-LOCATION UPDATE
    /// COMMAND sent on the first one made it abandon the registration, start it again and report
    /// its groups a second time.
    fn note_unregistered_uplink(&mut self, issi: u32) {
        if self.client_mgr.client_is_known(issi) && self.config.state_read().subscribers.is_registered(issi) {
            return;
        }
        if self.reactive_recovery_settling.len() >= REACTIVE_RECOVERY_COOLDOWN_CAP {
            return;
        }
        self.reactive_recovery_settling.entry(issi).or_insert(REACTIVE_RECOVERY_SETTLE_TIMESLOTS);
    }

    /// Once per timeslot: run reactive recovery for the radios whose settle time is over. A radio
    /// that has registered meanwhile, or whose registration is being authenticated, is left alone
    /// by `maybe_reactive_recovery`.
    fn drive_reactive_recovery(&mut self, queue: &mut MessageQueue) {
        if self.reactive_recovery_settling.is_empty() {
            return;
        }
        let mut due = Vec::new();
        self.reactive_recovery_settling.retain(|&issi, left| {
            *left = left.saturating_sub(1);
            if *left == 0 {
                due.push(issi);
            }
            *left != 0
        });
        due.sort_unstable();
        for issi in due {
            self.maybe_reactive_recovery(queue, issi);
        }
    }

    fn maybe_reactive_recovery(&mut self, queue: &mut MessageQueue, issi: u32) {
        // Do not launch a second recovery/location-update procedure while this ISSI's
        // registration challenge is already in flight. The radio's RSSI proves presence,
        // but the held registration must be allowed to finish first.
        if self.auth_pending.get(&issi).is_some_and(|pending| {
            pending.held.is_some() && pending.started.elapsed() < T354
        }) || self.auth_result_pending.get(&issi).is_some_and(|p| p.started.elapsed() < T354)
           || self.auth_ack_pending.get(&issi).is_some_and(|(p, _)| p.started.elapsed() < T354) {
            tracing::debug!(
                "MM: suppressing reactive recovery for ISSI {} while registration authentication is pending",
                issi
            );
            return;
        }

        // Known identity and current reachability are distinct. A radio returning after a
        // presence timeout may still know its affiliations, but must re-register before the
        // subscriber registry and Brew advertise it as reachable again.
        let known = self.client_mgr.client_is_known(issi);
        if known && self.config.state_read().subscribers.is_registered(issi) {
            return;
        }
        // A (V)ASSI is never one of this network's ISSIs: a radio on an unknown one has to
        // migrate again (clause 16.4.1.1 b)), not be commanded to re-register on it.
        if self.visitors.is_visitor(issi) || self.config.config().multi_network.is_vassi(issi) {
            return;
        }
        // Let the proactive boot sweep own any ISSI it is already replaying, to avoid double-keying.
        if self.recovery_attempts.contains_key(&issi) {
            return;
        }

        let cfg = self.config.config();
        let rec = &cfg.recovery;
        let coverage_return = known && cfg.cell.presence_check_secs != 0;
        if !coverage_return && !rec.reactive_enabled {
            return;
        }
        // Never key a radio that isn't permitted on this network â€” same scoping as init_recovery:
        // the access-control whitelist plus the optional recovery allowlist.
        let permitted = cfg.security.is_issi_allowed(issi)
            && (coverage_return || rec.issi_allowlist.is_empty() || rec.issi_allowlist.contains(&issi));
        if !permitted {
            return;
        }
        let cooldown = std::time::Duration::from_secs(rec.reactive_cooldown_secs);

        let now = std::time::Instant::now();
        if let Some(&last) = self.reactive_recovery_cooldown.get(&issi) {
            if now.duration_since(last) < cooldown {
                // Already commanded recently â€” give it time to answer rather than spamming COMMANDs
                // across the burst of RSSI samples a single PTT produces.
                return;
            }
        }
        // Prune lapsed entries before growing the map past its safety cap.
        if self.reactive_recovery_cooldown.len() >= REACTIVE_RECOVERY_COOLDOWN_CAP {
            self.reactive_recovery_cooldown.retain(|_, t| now.duration_since(*t) < cooldown);
        }
        self.reactive_recovery_cooldown.insert(issi, now);

        tracing::info!(
            "MM: ISSI {} active on uplink without a current registration; requesting a location update",
            issi
        );
        // handle = 0: addressed by ISSI on the MCCH (see send_d_location_update_command).
        if coverage_return {
            if let Some(receipt) = self.send_registration_check(queue, issi, true) {
                self.client_mgr.queue_registration_command(issi, now);
                self.registration_probe_receipts.insert(issi, receipt);
            }
        } else {
            self.send_d_location_update_command(queue, issi, 0);
        }
    }

    fn emit_subscriber_update(&self, queue: &mut MessageQueue, issi: u32, groups: Vec<u32>, action: BrewSubscriberAction) {
        // If brew is active, forward subscriber updates to the Brew entity.
        // Register/Deregister must always be sent for brew-routable ISSIs,
        // even when there are no group affiliations yet. The Brew worker
        // decides whether to send REGISTER or REREGISTER based on its own state.
        // Affiliate/Deaffiliate only sent when there are brew-routable groups.
        if net_brew::is_site_linked(&self.config) {
            // Linked multi-cell: the site switch tracks every radio and group for cross-cell
            // routing, and applies the Brew filters below before anything reaches the network.
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Mm,
                dest: TetraEntity::Brew,
                msg: SapMsgInner::MmSubscriberUpdate(MmSubscriberUpdate {
                    issi,
                    groups: groups.clone(),
                    action,
                }),
            });
        } else if net_brew::is_active(&self.config) {
            let brew_groups = groups
                .iter()
                .filter(|gssi| net_brew::is_brew_gssi_routable(&self.config, **gssi))
                .copied()
                .collect::<Vec<u32>>();
            let should_send = match action {
                BrewSubscriberAction::Register | BrewSubscriberAction::Deregister => net_brew::is_brew_issi_routable(&self.config, issi),
                BrewSubscriberAction::Affiliate | BrewSubscriberAction::Deaffiliate => !brew_groups.is_empty(),
            };
            if should_send {
                let brew_update = MmSubscriberUpdate {
                    issi,
                    groups: brew_groups,
                    action,
                };
                let msg = SapMsg {
                    sap: Sap::Control,
                    src: TetraEntity::Mm,
                    dest: TetraEntity::Brew,
                    msg: SapMsgInner::MmSubscriberUpdate(brew_update),
                };
                queue.push_back(msg);
            }
        }

        // Always emit an update to the Cmce entity
        let mm_update = MmSubscriberUpdate { issi, groups, action };
        let msg = SapMsg {
            sap: Sap::Control,
            src: TetraEntity::Mm,
            dest: TetraEntity::Cmce,
            msg: SapMsgInner::MmSubscriberUpdate(mm_update),
        };
        queue.push_back(msg);
    }

    /// ISSI whitelist gate. The dashboard can override the config whitelist at runtime (the state
    /// override takes precedence so edits apply without a restart); the configured
    /// `whitelist_mode` governs how whichever list is effective is read — in particular whether an
    /// empty list means "open network" or "deny all".
    fn issi_allowed(&self, issi: u32) -> bool {
        // A visitor's (V)ASSI: its home ISSI passed this gate at the first location update.
        if self.visitors.is_visitor(issi) {
            return true;
        }
        let state = self.config.state_read();
        self.config.config().security.allows(issi, state.issi_whitelist_override.as_deref())
    }

    /// May an unauthenticated teardown (U-ITSI-DETACH, or the migrating-location-update release)
    /// claiming `issi` on L2 `handle` be honoured?
    ///
    /// TETRA air-interface authentication (EN 300 392-7) is not implemented, so the source SSI of
    /// an uplink PDU is unverifiable and ISSIs are observable on air — a forged detach carrying a
    /// victim's ISSI would otherwise knock that radio off Brew, local call/SDS delivery and the
    /// dashboard, and a replay keeps it off. Two gates remain available: the operator may refuse
    /// to honour unauthenticated teardown at all, and the claimed ISSI must currently be
    /// registered on the same L2 context its registration used.
    fn teardown_authorized(&self, issi: u32, handle: u32, what: &str) -> bool {
        if !self.config.config().security.honour_unauthenticated_detach {
            tracing::warn!(
                "MM: ignoring {} for ISSI {} — [security] honour_unauthenticated_detach = false",
                what,
                issi
            );
            return false;
        }
        if !self.client_mgr.is_registered_on_handle(issi, handle) {
            tracing::warn!(
                "MM: ignoring {} for ISSI {} — not registered on this L2 context (forged or replayed teardown?)",
                what,
                issi
            );
            return false;
        }
        true
    }

    /// ISSIs that must never be evicted to make room in the client registry: anything CMCE
    /// currently has on a traffic channel (individual-call participants are keyed by ISSI in
    /// `active_call_ts`, so a radio mid-call/PTT is protected).
    fn call_protected_issis(&self) -> HashSet<u32> {
        self.config.state_read().active_call_ts.keys().copied().collect()
    }

    fn deregister_subscriber(&mut self, issi: u32) {
        self.config.state_write().subscribers.deregister(issi);
        self.radio_snapshot_dirty = true;
    }

    /// Discard per-ISSI state from an ended registration. An LLC ACK, group
    /// report, or OTAR result belonging to the old session must never be able
    /// to finish or change the next registration for the same ISSI.
    fn clear_registration_transients(&mut self, issi: u32) {
        self.auth_pending.remove(&issi);
        self.auth_passed.remove(&issi);
        self.registration_authenticated.remove(&issi);
        self.infra_cipher_pending.remove(&issi);
        self.infra_cipher_watch.remove(&issi);
        self.infra_cipher_declined.remove(&issi);
        self.dck.remove(&issi);
        self.auth_result_pending.remove(&issi);
        self.auth_ack_pending.remove(&issi);
        self.cck_pending.remove(&issi);
        self.config.state_write().sc3_dcks.remove(&issi);
        self.config.state_write().sc3_status.remove(&issi);
        self.otar_pending.remove(&issi);
        self.pending_ciphering.remove(&issi);
        self.registration_encryption.remove(&issi);
        self.group_report_in_flight.remove(&issi);
        self.group_report_requested_at.remove(&issi);
        self.attach_overflow_remainder.remove(&issi);
        self.registration_probe_receipts.remove(&issi);
    }

    fn rx_u_itsi_detach(&mut self, _queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_u_itsi_detach");
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let pdu = match UItsiDetach::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing UItsiDetach: {:?} {}", e, prim.sdu.dump_bin());
                return;
            }
        };

        // Check if we can satisfy this request, print unsupported stuff
        if !Self::feature_check_u_itsi_detach(&pdu) {
            tracing::error!("Unsupported critical features in UItsiDetach");
            return;
        }

        let ssi = prim.received_address.ssi;
        // Access control BEFORE any state mutation: a non-whitelisted ISSI must never be able to
        // touch the registry, Brew or the dashboard, not even to tear something down.
        if !self.issi_allowed(ssi) {
            tracing::warn!("MM: ISSI {} not in whitelist, ignoring UItsiDetach", ssi);
            return;
        }
        // Unauthenticated teardown gate — see teardown_authorized.
        if !self.teardown_authorized(ssi, prim.handle, "U-ITSI-DETACH") {
            return;
        }


        // A valid U-ITSI-DETACH terminates the current registration
        // and authentication context for this ISSI.
        if self.auth_pending.contains_key(&ssi) || self.auth_result_pending.contains_key(&ssi) || self.auth_ack_pending.contains_key(&ssi) {
            tracing::info!("MM: cancelling pending authentication for ISSI {} after U-ITSI-DETACH", ssi);
        }
        self.clear_registration_transients(ssi);
        let detached_client = self.client_mgr.remove_client(ssi);
        if let Some(client) = detached_client {
            self.deregister_subscriber(ssi);
            if !client.groups.is_empty() {
                let groups: Vec<u32> = client.groups.iter().copied().collect();
                self.emit_subscriber_update(_queue, ssi, groups, BrewSubscriberAction::Deaffiliate);
            }
            self.emit_subscriber_update(_queue, ssi, Vec::new(), BrewSubscriberAction::Deregister);
        } else {
            tracing::warn!("Received UItsiDetach for unknown client with SSI: {}", ssi);
            // return;
        };
        // Deregistration ends the (V)ASSI (clause 16.4.7.2).
        if let Some(v) = self.visitors.remove(ssi) {
            self.config.state_write().multi_network.visitors.remove(&ssi);
            tracing::info!("MM: visitor {}:{} detached, (V)ASSI {} released", v.mni, v.issi, ssi);
        }
        self.group_report_requested_at.remove(&ssi);
        self.attach_overflow_remainder.remove(&ssi);
        self.recovery_mark_dirty();
    }

    fn rx_u_location_update_demand(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        self.rx_u_location_update_demand_inner(queue, message, true);
    }

    /// Replays a registration whose original attempt was already counted before authentication.
    /// Do not charge the per-ISSI rate limiter a second time for the same held SAP message.
    fn rx_u_location_update_demand_replay(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        self.rx_u_location_update_demand_inner(queue, message, false);
    }

    fn rx_u_location_update_demand_inner(
        &mut self,
        queue: &mut MessageQueue,
        mut message: SapMsg,
        count_rate_limit: bool,
    ) {
        tracing::trace!("rx_location_update_demand");
        // Kept unparsed so it can be replayed once the radio has authenticated.
        let unparsed = message.clone();
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let pdu = match ULocationUpdateDemand::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing ULocationUpdateDemand: {:?} {}", e, prim.sdu.dump_bin());
                return;
            }
        };

        let issi = prim.received_address.ssi;
        let handle = prim.handle;

        // ISSI whitelist check â€” FIRST, ahead of every Brew/registry mutation below (including the
        // migration release), so a non-whitelisted ISSI can never mutate state. It used to sit
        // after the migration branch, which let a barred radio tear a victim down before the gate
        // was ever consulted.
        if !self.issi_allowed(issi) {
            tracing::warn!("MM: ISSI {} not in whitelist, rejecting registration", issi);
            // Access-control cause, NOT MigrationNotSupported: telling a barred radio "migration
            // not supported" sends a conformant terminal hunting for another cell instead of
            // staying off, and never shows the user an access-denied.
            Self::send_d_location_update_reject_cause(
                queue,
                issi,
                handle,
                pdu.location_update_type,
                pdu.address_extension,
                RejectCause::ItsiAtsiUnknown,
            );
            return;
        }

        // The terminal answered with a location update â€” stop the restart-recovery replay to it
        // regardless of how this update is handled below (migration reject, whitelist reject, or
        // normal registration). Hoisted above all early-returns so a migrating/rejected terminal
        // isn't replayed to forever. No-op when recovery is disabled / ISSI not pending.
        self.recovery_confirm(issi);

        // Migrating location update (clause 16.4.1.1): case b) a radio of another network that
        // Multi Network accepts gets a (V)ASSI by identity exchange, case c) a radio of this
        // network coming back registers as usual. Everything else keeps the old answer:
        // "Migration not supported" (12, table 16.81) so the MS can act on it.
        let migrating = matches!(
            pdu.location_update_type,
            LocationUpdateType::MigratingLocationUpdating | LocationUpdateType::ServiceRestorationMigratingLocationUpdating
        );
        let migration = if migrating { self.migration_case(pdu.address_extension) } else { Migration::Refused };
        if let Migration::Visitor(mni) = migration {
            self.start_identity_exchange(queue, prim.received_address, handle, &pdu, mni);
            return;
        }
        // The second U-LOCATION UPDATE DEMAND of case b) (and every later one) comes on the
        // visitor's (V)ASSI and names its ITSI again: MNI in the address extension, ISSI in the
        // SSI element.
        if let Some(visitor) = self.visitors.get(issi).cloned() {
            let mni_ok = pdu.address_extension.is_none_or(|ext| Mni::from_address_extension(ext) == visitor.mni);
            let issi_ok = pdu.ssi.is_none_or(|ssi| ssi as u32 == visitor.issi);
            if !mni_ok || !issi_ok {
                tracing::warn!(
                    "MM: (V)ASSI {} belongs to {}:{}, location update names {:?}:{:?} — rejecting",
                    issi,
                    visitor.mni,
                    visitor.issi,
                    pdu.address_extension.map(Mni::from_address_extension),
                    pdu.ssi
                );
                self.visitors.remove(issi);
                self.config.state_write().multi_network.visitors.remove(&issi);
                Self::send_d_location_update_reject_cause(
                    queue,
                    issi,
                    handle,
                    pdu.location_update_type,
                    pdu.address_extension,
                    RejectCause::ItsiAtsiUnknown,
                );
                return;
            }
            // Visible to the Brew worker before anything of this radio goes to the network:
            // there it is the home ISSI (extension `mni`).
            self.config.state_write().multi_network.visitors.insert(issi, (visitor.mni, visitor.issi));
        } else if !migrating && self.config.config().multi_network.is_vassi(issi) {
            // A (V)ASSI this station did not give (another station or cell, or before a restart):
            // never a radio of this network. "ITSI/ATSI unknown" makes it invalid in the MS
            // (clause 16.4.7.3), so it has to register again with its own ITSI.
            tracing::info!("MM: unknown (V)ASSI {} — rejecting with ITSI/ATSI unknown", issi);
            Self::send_d_location_update_reject_cause(
                queue,
                issi,
                handle,
                pdu.location_update_type,
                pdu.address_extension,
                RejectCause::ItsiAtsiUnknown,
            );
            return;
        } else if !migrating && self.names_other_network(pdu.address_extension) {
            // An ITSI of another network that is not migrating: it holds no valid registration
            // here, so case b) of clause 16.4.1.1 applies (identity exchange), never a
            // registration under its bare ISSI, which here is a radio of this network. A radio
            // does this when it answers a D-LOCATION UPDATE COMMAND after its home changed.
            // "ITSI/ATSI unknown" makes the registration invalid in the MS (clause 16.4.7.3), so
            // it registers again, as a migrating radio.
            tracing::info!(
                "MM: ISSI {} of network {} sent a {:?} — not registered here, rejecting with ITSI/ATSI unknown",
                issi,
                pdu.address_extension.map(Mni::from_address_extension).map(|m| m.to_string()).unwrap_or_default(),
                pdu.location_update_type
            );
            Self::send_d_location_update_reject_to(
                queue,
                prim.received_address,
                handle,
                pdu.location_update_type,
                pdu.address_extension,
                RejectCause::ItsiAtsiUnknown,
                None,
            );
            return;
        }
        if migrating && migration == Migration::Refused {
            // Terminal wants to migrate to another network (e.g. SmartConnect).
            // We don't implement D-LOCATION-UPDATE-PROCEEDING identity exchange (ETSI Â§16.4.1.1 case b),
            // so we can't accept migration formally. But we MUST release the terminal from Brew
            // so the destination network can register it without identity conflict.
            // Send REJECT so terminal knows to try the other network, but first deregister from Brew.
            //
            // The release is a teardown keyed purely off the (unauthenticated) source SSI, so it
            // goes through the same gate as U-ITSI-DETACH: a forged migrating update carrying a
            // victim's ISSI must not release that victim. The REJECT itself is always sent â€” it
            // mutates nothing.
            if self.teardown_authorized(issi, handle, "migrating location update") {
                tracing::info!("MM: ISSI {} migrating to another network â€” releasing from Brew", issi);
                self.clear_registration_transients(issi);
                let detached = self.client_mgr.remove_client(issi);
                if let Some(client) = detached {
                    self.deregister_subscriber(issi);
                    if !client.groups.is_empty() {
                        let groups: Vec<u32> = client.groups.iter().copied().collect();
                        self.emit_subscriber_update(queue, issi, groups, BrewSubscriberAction::Deaffiliate);
                    }
                    self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
                }
                self.recovery_mark_dirty();
            }
            // Layer 2 answers on the address the request came on: the USSI (clause 16.4.1.1 b)).
            Self::send_d_location_update_reject_to(
                queue,
                prim.received_address,
                handle,
                pdu.location_update_type,
                pdu.address_extension,
                RejectCause::MigrationNotSupported,
                None,
            );
            return;
        }

        // Per-source-ISSI registration rate limit. A flood cannot churn the registry (or the
        // dashboard, or Brew) faster than this even while it stays under the size cap. Dropped
        // silently: answering would itself be an amplifier.
        // While an authentication challenge already holds this ISSI's registration, newer
        // location updates only replace the held message. They are not new registration attempts
        // and must not exhaust the per-minute budget while the radio answers the challenge.
        let registration_auth_pending = self.auth_pending.get(&issi).is_some_and(|pending| {
            pending.held.is_some() && pending.started.elapsed() < T354
        }) || self.auth_result_pending.get(&issi).is_some_and(|p| p.started.elapsed() < T354)
           || self.auth_ack_pending.get(&issi).is_some_and(|(p, _)| p.started.elapsed() < T354);
        if count_rate_limit
            && !registration_auth_pending
            && !self.client_mgr.allow_registration(issi)
        {
            tracing::warn!("MM: ISSI {} exceeded the registration rate limit â€” dropping this location update", issi);
            return;
        }

        // A fresh registration may return in clear while an old encrypted session is
        // still known (lost detach / rapid DMO -> TMO). Pin only this MM exchange to
        // the received mode; keep the active traffic key until the new accept is ACKed.
        self.process_pending_ciphering();
        if count_rate_limit && !registration_auth_pending {
            self.pending_ciphering.remove(&issi);
            self.registration_encryption.insert(issi, prim.encrypted);
            tracing::info!("MM: ISSI {} registration transport {}, previous ciphering {}", issi,
                if prim.encrypted { "encrypted" } else { "clear" },
                self.config.state_read().subscribers.encrypted(issi).unwrap_or(false));
        }

        // Authentication (EN 300 392-7 clause 4): challenge the radio first when configured; the
        // registration is held and replayed here once it has proved its K.
        if self.authentication_gate(queue, issi, handle, pdu.location_update_type, pdu.address_extension, pdu.authentication_uplink.as_ref().and_then(|a| a.rand2), unparsed) {
            return;
        }

        // A successfully authenticated new SC3 ITSI attach supersedes a recovery
        // command issued to the previous session. Do not wait for its group report.
        if self.is_class3() && pdu.location_update_type == LocationUpdateType::ItsiAttach {
            self.group_report_in_flight.remove(&issi);
            self.group_report_requested_at.remove(&issi);
            self.attach_overflow_remainder.remove(&issi);
        }

        // Air interface encryption (EN 300 392-7 clause 6.5): class 2 radios register with the
        // cell's SCK; radios without AIE register in clear (mixed cell).
        // A fresh ITSI attach gives a radio that declined SwMI-initiated ciphering another go
        // (it may have been keyed in between).
        if pdu.location_update_type == LocationUpdateType::ItsiAttach {
            self.infra_cipher_declined.remove(&issi);
        }
        let (ciphering, preferred) = {
            let cfg = self.config.config();
            let aie = crate::aie::effective(&cfg);
            let ms_sck_capable = pdu.class_of_ms.as_ref().is_some_and(|c| c.sck_encryption);
            let swmi_initiated = cfg.security.swmi_initiated_ciphering && !self.infra_cipher_declined.contains(&issi);
            (
                crate::aie::registration_decision(aie, pdu.cipher_control, pdu.ciphering_parameters, ms_sck_capable, swmi_initiated),
                aie.map(crate::aie::preferred_parameters),
            )
        };
        let ciphering = match ciphering {
            crate::aie::CipherDecision::Clear => None,
            crate::aie::CipherDecision::Encrypted(params) => Some(params),
            crate::aie::CipherDecision::Reject(cause) => {
                tracing::warn!(
                    "MM: ISSI {} asked for ciphering {:?} the cell does not offer — rejecting with {:?}",
                    issi,
                    pdu.ciphering_parameters.map(tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters::from_bits),
                    cause
                );
                Self::send_d_location_update_reject_ciphering(
                    queue,
                    issi,
                    handle,
                    pdu.location_update_type,
                    pdu.address_extension,
                    cause,
                    preferred,
                );
                return;
            }
            crate::aie::CipherDecision::Unsupported => {
                tracing::error!("MM: ISSI {} asked for ciphering but AIE is not active on this cell", issi);
                return;
            }
        };

        // Check if we can satisfy this request, print unsupported stuff
        if !Self::feature_check_u_location_update_demand(&pdu) {
            tracing::error!("Unsupported critical features in ULocationUpdateDemand");
            return;
        }

        // Handle Energy Saving Mode request (clause 23.7.6).
        // We honour the mode requested by the MS (capped at Eg3 for safety).
        // LLC retransmissions ensure DL messages are delivered even when the MS is sleeping:
        // the BS retransmits on the next monitoring window automatically.
        // frame_number and multiframe_number are derived from ISSI to spread MSs evenly
        // across monitoring slots and avoid simultaneous wake-ups.
        // Per clause 16.7.1 NOTE 1: "The BS may allocate a different energy saving mode
        // than requested and the BS assumes that the allocated value will be used."
        // For DemandLocationUpdating (response to D-LOCATION-UPDATE-COMMAND), the terminal
        // often omits energy_saving_mode from the PDU. In that case, reuse the previously
        // stored ESM â€” client_mgr retains it because we no longer remove_client at T351 expiry.
        // Preserve energy saving mode across re-registrations.
        // If the terminal omits ESM from the PDU (common after T351 expiry),
        // reuse the previously granted mode so the terminal stays in EE mode.
        // We no longer filter out StayAlive â€” if that's what was granted before, keep it.
        let prior_esm = self.client_mgr.get_client_by_issi(issi).map(|c| c.energy_saving_mode);
        let effective_esm_request = pdu.energy_saving_mode.or(prior_esm);

        let esi = effective_esm_request.map(|esm| Self::grant_energy_saving(issi, esm));

        // Registry cap. A new ISSI may only be admitted once there is room: first make room by
        // evicting idle unaffiliated clients (LRU, never a radio mid-call or with affiliations),
        // and if the registry is still full refuse with Congestion rather than growing the heap
        // until the cell is OOM-killed. Known ISSIs are unaffected â€” they re-register in place.
        if !self.client_mgr.client_is_known(issi) {
            let protected = self.call_protected_issis();
            for evicted in self.client_mgr.enforce_client_cap(&protected) {
                self.deregister_subscriber(evicted);
                self.emit_subscriber_update(queue, evicted, Vec::new(), BrewSubscriberAction::Deregister);
            }
            if self.client_mgr.at_capacity() {
                tracing::warn!(
                    "MM: client registry full ({} clients) â€” refusing registration of ISSI {} with Congestion",
                    self.client_mgr.client_count(),
                    issi
                );
                Self::send_d_location_update_reject_cause(
                    queue,
                    issi,
                    handle,
                    pdu.location_update_type,
                    pdu.address_extension,
                    RejectCause::Congestion,
                );
                return;
            }
        }

        // Restart recovery: this terminal answered (re-registered), so stop replaying
        // D-LOCATION-UPDATE-COMMANDs to it. The coverage-return re-affiliation block below then
        // restores its CMCE/Brew group state. No-op when recovery is disabled / ISSI not pending.
        self.recovery_confirm(issi);

        let was_pending = self.client_mgr.is_pending_command(issi);
        let is_new = !self.client_mgr.client_is_known(issi);
        // A client still known to client_mgr but absent from the subscriber registry was dropped by
        // a T351 confirmed-gone expiry (we keep the client to preserve its groups). On its return
        // we must re-add it to the registry + dashboard + Brew, or it stays invisible and SDS to it
        // is misrouted as non-local. Sampled before the coverage-return re-affiliation below, whose
        // affiliate() would otherwise recreate the registry entry and mask the drop.
        let was_dropped = !is_new && !self.config.state_read().subscribers.is_registered(issi);
        if !is_new {
            // The terminal is re-registering while already known: a RoamingLocationUpdating after
            // a PTT/RF blip (Sepura/Motorola do this routinely), a PeriodicLocationUpdating renewing
            // T351, or a DemandLocationUpdating answering our COMMAND. In every case the radio is
            // PRESENT, so we must NOT tear down its registration or group affiliations here.
            //
            // A previous version treated a RoamingLocationUpdating older than 120s as a reboot and
            // ran a Deaffiliate -> Deregister -> Register -> Affiliate "reset". That reset was
            // net-harmful: the transient group_listeners -> 0 made CMCE drop the radio's ACTIVE
            // group call (drop_group_calls_if_unlistened), and the brief "unknown subscriber" window
            // made a PTT in that gap hit "no listeners" -- which the terminal reads as a network
            // error and fully disconnects (the "radio constantly disconnects from the BTS" report).
            // It re-affiliated the SAME groups immediately afterwards, so the reset only ever flapped
            // the call. Genuine group-set changes are reconciled by the group-identity processing
            // further down and by explicit U-ATTACH-DETACH, so no reset is needed here.
            if was_pending {
                tracing::info!("MM: ISSI {} re-registered after T351 COMMAND (Brew already holds it)", issi);
            }
            // Always reset the registration timer on any re-registration
            self.client_mgr.reset_registration_timer(issi);
        }
        // Determine if we need to emit Register toward Brew. Only when Brew was actually torn down
        // (or never had this ISSI):
        //   A) Terminal is genuinely new (never seen before).
        //   B) Terminal is known but re-attaching via ItsiAttach â€” migrated from another network.
        //   C) Terminal was dropped from Brew at a T351 confirmed-gone (second) expiry and is now
        //      back (was_dropped); the re-add path above already restored it locally.
        // A plain T351 re-registration (was_pending) is deliberately NOT here: teardown no longer
        // happens at first expiry, so Brew still holds the subscriber â€” re-registering would be a
        // needless REGISTER every interval (the Brew flap this avoids).
        let is_itsi_attach = pdu.location_update_type == LocationUpdateType::ItsiAttach;
        // Case c) (a radio of this network back from another one) is a fresh registration too.
        let needs_brew_register = is_new || (!is_new && is_itsi_attach) || was_dropped || migration == Migration::Home;

        if is_new {
            match self.client_mgr.try_register_client(issi, true) {
                Ok(_) => {
                    self.config.state_write().subscribers.register(issi);
                }
                Err(e) => {
                    tracing::warn!("Failed registering roaming MS {}: {:?}", issi, e);
                    return;
                }
            }
        } else if let Err(e) = self.client_mgr.set_client_state(issi, MmClientState::Attached) {
            tracing::warn!("Failed updating roaming MS {}: {:?}", issi, e);
            return;
        }
        // Re-add a radio that had been dropped by a T351 confirmed-gone expiry. The client never
        // left client_mgr (PTT keeps working), but the subscriber registry and the dashboard were
        // torn down at the drop; restore both so SDS routing and the dashboard reflect reality.
        // register() resets attached_groups â€” the group-identity processing / coverage-return
        // re-affiliation below rebuilds them, so this must run before either.
        if was_dropped {
            self.config.state_write().subscribers.register(issi);
            if let Some(sink) = &self.telemetry {
                sink.send(crate::net_telemetry::TelemetryEvent::MsRegistration { issi });
            }
            tracing::info!(
                "MM: ISSI {} re-appeared after T351 drop â€” re-registered in dashboard + subscriber registry",
                issi
            );
        }
        if needs_brew_register {
            if !is_new && is_itsi_attach {
                tracing::info!(
                    "MM: ISSI {} re-attaching via ItsiAttach (returned from another network) â€” re-registering in Brew",
                    issi
                );
            }
            self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Register);
        }

        // Always update the last known L2 handle so we can send downlink PDUs later
        // (e.g. D-LOCATION-UPDATE-COMMAND after Brew reconnection).
        self.client_mgr.set_client_handle(issi, handle);

        // Store energy saving mode and monitoring window in client state
        let esm = esi.as_ref().map(|e| e.energy_saving_mode).unwrap_or(EnergySavingMode::StayAlive);
        let _ = self.client_mgr.set_client_energy_saving_mode(issi, esm);
        self.mirror_ee_cycle_to_registry(issi, esm);
        let mf = esi.as_ref().and_then(|e| e.frame_number);
        let mmf = esi.as_ref().and_then(|e| e.multiframe_number);
        let _ = self.client_mgr.set_client_monitoring_window(issi, mf, mmf);

        // Process optional GroupIdentityLocationDemand field
        let groups_with_registration = pdu.group_identity_location_demand.is_some();
        let gila = if let Some(mut gild) = pdu.group_identity_location_demand {
            let mut forms = HashMap::new();
            if let Some(giu) = gild.group_identity_uplink.take() {
                let (local, f) = self.localize_group_uplink(issi, giu);
                forms = f;
                gild.group_identity_uplink = Some(local);
            }
            gild.group_identity_uplink = gild
                .group_identity_uplink
                .map(|giu| self.aie_filter_group_attach(issi, ciphering.is_some(), giu));
            let mut refused_gid = Vec::new();
            if let Some(giu) = gild.group_identity_uplink.take() {
                let (admitted, refused) = self.group_access_split(issi, giu);
                gild.group_identity_uplink = Some(admitted);
                refused_gid = refused;
            }
            // ETSI Table 16.49 (clause 16.10.17): mode=1 means "detach all currently
            // attached group identities and attach group identities defined in the
            // group identity uplink element."
            // Only the groups missing from the new list are detached; unchanged affiliations stay
            // in place so CMCE and Brew never see them flap.
            if gild.group_identity_attach_detach_mode == 1 {
                self.reconcile_group_replacement(queue, issi, gild.group_identity_uplink.as_deref().unwrap_or(&[]));
            }

            // Try to attach to requested groups, then build GroupIdentityLocationAccept element
            let mut accepted_groups = if let Some(giu) = &gild.group_identity_uplink {
                Some(self.try_attach_detach_groups(queue, issi, &giu))
            } else {
                None
            };
            // Refused by the group-access rules: listed with their reason (clauses 16.8.2, 16.10.23).
            let any_refused = !refused_gid.is_empty();
            if let Some(list) = accepted_groups.as_mut() {
                self.address_groups_for(issi, list, &forms, true);
            }
            self.forget_refused_shared(issi, &refused_gid);
            self.address_groups_for(issi, &mut refused_gid, &forms, false);
            if any_refused {
                accepted_groups.get_or_insert_with(Vec::new).extend(refused_gid);
            }
            let gila = GroupIdentityLocationAccept {
                group_identity_accept_reject: u8::from(any_refused),
                group_identity_downlink: accepted_groups,
            };

            Some(gila)
        } else {
            // No GroupIdentityLocationAccept element present
            None
        };

        // Coverage-return re-affiliation (fixes "PTT no longer works after leaving and
        // returning to coverage", workaround = DMOâ†’TMO).
        //
        // Sequence that breaks PTT:
        //   1. MS affiliates to a GSSI â†’ CMCE group_listeners[gssi] += 1. PTT works.
        //   2. MS leaves coverage; BS T351 expires and emits Deregister to CMCE, which
        //      does dec_group_listener() â†’ the GSSI now has 0 listeners.
        //   3. MS returns. Because we hand out attachment_lifetime=0 (persistent), the MS
        //      believes it is still affiliated and sends a plain location update WITHOUT a
        //      group identity report.
        //   4. MM re-registers the MS but never re-affiliates the groups â†’ CMCE still has
        //      0 listeners for the GSSI â†’ the next PTT is rejected with "no listeners"
        //      ("please wait" on the radio). DMOâ†’TMO forces an ItsiAttach with a full group
        //      report, which is why that clears it.
        //
        // Fix: when a *known* MS re-registers without supplying a group report, but we
        // still hold groups for it in client_mgr, re-emit Affiliate for those groups so
        // CMCE's group_listeners (and Brew) are resynced with what the MS believes.
        if !is_new && !groups_with_registration {
            let stored_groups: Vec<u32> = self
                .client_mgr
                .get_client_by_issi(issi)
                .map(|c| c.groups.iter().copied().collect())
                .unwrap_or_default();
            if !stored_groups.is_empty() {
                tracing::info!(
                    "MM: ISSI {} re-registered without group report but has {} stored group(s) {:?} â€” re-affiliating to resync CMCE/Brew (coverage-return fix)",
                    issi,
                    stored_groups.len(),
                    stored_groups
                );
                {
                    let mut state = self.config.state_write();
                    for &gssi in &stored_groups {
                        state.subscribers.affiliate(issi, gssi);
                    }
                }
                self.emit_subscriber_update(queue, issi, stored_groups.clone(), BrewSubscriberAction::Affiliate);
                // Refresh the dashboard's group list for this MS. It may have just been re-added
                // with an empty entry by the T351-drop recovery above, and coverage-return emits no
                // per-group telemetry otherwise, so the radio would show with no groups.
                self.emit_group_snapshots(issi);
            }
        }

        // Store and log class_of_ms
        if let Some(ref class) = pdu.class_of_ms {
            tracing::info!("MS {} class_of_ms: {}", issi, class);
            let class = RadioClass {
                multislot: class.multislot_phase_mod,
                duplex: class.freq_simplex_duplex,
                fast_switching: class.fast_switching,
            };
            if self.config.state_read().radio_classes.get(&issi) != Some(&class) {
                self.config.state_write().radio_classes.insert(issi, class);
            }
        }
        // Per ETSI EN 300 392-2 clause 16.9.4: if the MS signals clch_needed=true or
        // common_scch=true, the BS must populate scch_information_and_distribution_on_18th_frame
        // so the MS knows which timeslots carry SCCH on frame 18.
        // Without this, MS with scan list active stays in scan mode and blocks PTT.
        // Value 0x01: 1 SCCH on frame 18, assigned to TS1 (our MCCH/control channel).
        // Bits: b1-b2 = 01 (1 SCCH), b3-b6 = 0000 (TS2/3/4 not used as SCCH).
        let scch_info = pdu
            .class_of_ms
            .as_ref()
            .and_then(|c| if c.clch_needed || c.common_scch { Some(0x01u64) } else { None });

        let _ = self.client_mgr.set_client_class_of_ms(issi, pdu.class_of_ms);
        match ciphering {
            Some(params) => tracing::info!(
                "MS {} negotiated encrypted ({}) — awaiting D-LOCATION-UPDATE-ACCEPT LLC ACK",
                issi,
                params
            ),
            None => tracing::debug!(
                "MS {} negotiated clear — awaiting D-LOCATION-UPDATE-ACCEPT LLC ACK",
                issi
            ),
        }

        // Reset periodic registration timer on every successful registration.
        self.client_mgr.reset_registration_timer(issi);

        // Registration / affiliation / EE state changed â€” persist for restart recovery (debounced).
        self.recovery_mark_dirty();

        // The location update accept type "shall indicate the type of registration" (TS 100 392-2
        // clause 16.10.35a, table 16.68), so the accept names the registration the MS asked for.
        // Tables 16.67 and 16.68 differ only in the migrating values: 001 is "temporary
        // registration" in the accept, and 101 stands for both migrating requests (case c) here).
        // Some radios key attach-completion off the accept type. The periodic interval is not
        // carried in D-LOCATION-UPDATE-ACCEPT; this stack re-attracts radios with an explicit
        // D-LOCATION-UPDATE-COMMAND at T351 expiry (see tick_start).
        let accept_type = if migrating {
            LocationUpdateType::ServiceRestorationMigratingLocationUpdating
        } else {
            pdu.location_update_type
        };
        // A visitor's accept carries its MNI (clause 16.4.1.1: the MS checks it against its ITSI)
        // and its (V)ASSI.
        let visitor_mni = self.visitors.get(issi).map(|v| v.mni);

        let authentication_downlink = if ciphering.is_some_and(|c| c.class3) {
            let Some(cck) = self.cck_information(issi) else {
                tracing::error!("MM: no authenticated DCK/CCK for SC3 registration ISSI {}", issi);
                return;
            };
            self.cck_pending.insert(issi, Instant::now());
            self.sc3_cck(issi, "registration_sent");
            Some(AuthenticationDownlink { r1: true, tei_request: false, cck: Some(cck) })
        } else if self.r1_for_accept.remove(&issi).is_some_and(|at| at.elapsed() < AUTH_PASS_GRACE) {
            // Class 1 / 2: the authentication combined with this registration is reported here
            // too, "appended to D-LOCATION UPDATE ACCEPT to inform the MS about the result of an
            // authentication procedure which has been combined with registration" (EN 300 392-7
            // clause A.7.1, Figure 4.27); no cipher key travels with it.
            Some(AuthenticationDownlink { r1: true, tei_request: false, cck: None })
        } else { None };
        // Security downlink element (EN 300 392-7 clause A.7.3, Table A.35a): it carries the
        // authentication result R1 and information request flags, and the SwMI "shall only send"
        // it to an MS known to support it (clauses 4.4, 4.4a). Filled with the 10-bit ciphering
        // parameters it told an SC3 radio R1 = 0 next to the Authentication downlink's R1 = 1 and
        // broke Motorola registrations (v0.6.3), so it is normally absent. The one exception is a
        // SwMI-initiated ciphering (`[security] swmi_initiated_ciphering`, radio registered with
        // cipher control off): that radio asked for nothing, and this element carrying the cell's
        // ciphering parameters is what made such a terminal (Hytera PT580H) switch its SCK on.
        // Radios that request ciphering themselves never take this path.
        let infra_initiated = !pdu.cipher_control && ciphering.is_some_and(|c| !c.class3);
        let security_downlink = if infra_initiated {
            self.infra_cipher_pending.insert(issi);
            ciphering.map(|params| tetra_core::typed_pdu_fields::Type3FieldGeneric {
                field_id: 3, // MmType34ElemIdDl::SecurityDownlink
                len: 10,
                data: params.to_bits() as u128,
            })
        } else {
            self.infra_cipher_pending.remove(&issi);
            None
        };
        // Build D-LOCATION UPDATE ACCEPT pdu
        let pdu_response = DLocationUpdateAccept {
            location_update_accept_type: accept_type,
            ssi: Some(issi as u64),
            address_extension: visitor_mni.map(|m| m.address_extension() as u64),
            subscriber_class: None,
            energy_saving_information: esi,
            scch_information_and_distribution_on_18th_frame: scch_info,
            new_registered_area: None,
            security_downlink,
            group_identity_location_accept: gila,
            default_group_attachment_lifetime: None,
            authentication_downlink,
            group_identity_security_related_information: None,
            cell_type_control: None,
            proprietary: None,
        };

        // Convert pdu to bits
        let pdu_len = 4 + 3 + 24 + 1 + 1 + 1; // Minimal lenght; may expand beyond this. 
        let mut sdu = BitBuffer::new_autoexpand(pdu_len);
        pdu_response.to_bitbuf(&mut sdu).unwrap(); // we want to know when this happens
        sdu.seek(0);
        tracing::debug!("-> {} sdu {}", pdu_response, sdu.dump_bin());

        // Keep the current ciphering state until LLC confirms delivery of this accept.
        let tx_reporter = TxReporter::new();
        self.replace_pending_ciphering(issi, ciphering, tx_reporter.clone());
        if ciphering.is_some_and(|c| c.class3) { self.sc3_phase(issi, "awaiting_registration_ack"); }

        // Build and submit response prim
        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: prim.handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: self.registration_encryption.get(&issi).copied(),
                is_null_pdu: false,
                tx_reporter: Some(tx_reporter),
            }),
        };
        queue.push_back(msg);
        self.fetch_owed_group_change(queue, issi, groups_with_registration);

        if let Some(mni) = visitor_mni {
            if let Some(v) = self.visitors.get(issi)
                && !v.registered
            {
                tracing::info!("MM: visitor {}:{} registered on (V)ASSI {}", mni, v.issi, issi);
            }
            if let (Some(v), Some(sink)) = (self.visitors.get(issi), &self.telemetry) {
                // The dashboard lists the visitor under its home identity (display only).
                let network = self
                    .config
                    .state_read()
                    .multi_network
                    .server
                    .as_ref()
                    .and_then(|(_, nets)| nets.iter().find(|n| n.mni == mni).map(|n| n.name.clone()))
                    .unwrap_or_default();
                sink.send(crate::net_telemetry::TelemetryEvent::MsVisitor {
                    issi,
                    mcc: mni.mcc,
                    mnc: mni.mnc,
                    home_issi: v.issi,
                    network,
                });
            }
            self.visitors.confirm(issi);
        } else if migration == Migration::Home {
            tracing::info!("MM: ISSI {} back from another network (migration case c)", issi);
        }

        // A plain roaming registration: an MS with a circuit mode call would have asked for
        // service restoration roaming (clause 16.4 a)), so an individual call that moved here
        // with it on the network will not be restored. Demand location updating (an answer to
        // our COMMAND) says nothing about calls and is not reported.
        if pdu.location_update_type == LocationUpdateType::RoamingLocationUpdating
            && (net_brew::is_site_linked(&self.config)
                || (net_brew::is_active(&self.config) && net_brew::is_brew_issi_routable(&self.config, issi)))
        {
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Mm,
                dest: TetraEntity::Brew,
                msg: SapMsgInner::CmceCallControl(CallControl::RegisteredWithoutCall { issi }),
            });
        }

        // Send D-LOCATION-UPDATE-COMMAND to prompt a full re-registration (TEI + group
        // identity report) ONLY for a genuinely new (unknown) radio that didn't ITSI-attach
        // and didn't already include a group report.
        //
        // This mirrors BlueStation's behaviour and is deliberately narrow:
        //  - A new radio doing RoamingLocationUpdating without groups gets exactly one
        //    COMMAND so it re-registers with its group list.
        //  - A radio we ALREADY know never gets a COMMAND here. This is critical for
        //    receive-only devices like the Motorola TPG2200 pager, which never report any
        //    talkgroups: keying COMMAND at them on every update made them answer with yet
        //    another group-less RoamingLocationUpdating, producing an endless COMMAND loop
        //    and a permanent "Unit Not Attached" that even a kick couldn't clear (regression
        //    fixed here).
        //  - Motorola handsets (MTM800/MXP600) that answer a COMMAND with another
        //    RoamingLocationUpdating are now known on that second update, so they get no
        //    further COMMAND and can't loop.
        let has_groups = groups_with_registration;
        if is_new && pdu.location_update_type != LocationUpdateType::ItsiAttach && !has_groups {
            tracing::info!("Sending D-LOCATION UPDATE COMMAND to returning MS {} to request group report", issi);
            self.send_d_location_update_command(queue, issi, handle);
        }
        self.client_mgr.record_registration_uplink(issi, Instant::now());
        self.radio_snapshot_dirty = true;
    }

    /// Publish current client state on the MM owner thread. Reconnect requests and bursts of
    /// accepted registrations are coalesced without changing any RF or registration timers.
    fn publish_radio_state_snapshot(&mut self, now: Instant) {
        let config_generation = self.config.config_generation();
        if config_generation != self.radio_snapshot_config_generation {
            self.radio_snapshot_config_generation = config_generation;
            self.radio_snapshots_enabled = self.config.config().telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
            self.radio_snapshot_dirty = true;
        }
        if !self.radio_snapshots_enabled || self.config.retirement().is_some() {
            return;
        }
        let Some(sink) = &self.telemetry else { return };
        let generation = sink.radio_snapshot_generation();
        let interval = if self.radio_snapshot_dirty || generation != self.radio_snapshot_generation {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(5)
        };
        if self.radio_snapshot_last_emit.is_some_and(|last| now.saturating_duration_since(last) < interval) {
            return;
        }
        let cell = sink.cell_id();
        let state = self.config.state_read();
        let mut radios: Vec<_> = self
            .client_mgr
            .all_known_issis()
            .into_iter()
            .filter_map(|issi| {
                let client = self.client_mgr.get_client_by_issi(issi)?;
                if client.state != MmClientState::Attached || !state.subscribers.is_registered(issi) {
                    return None;
                }
                let last_uplink = client
                    .last_registration_uplink_time
                    .map_or(client.last_uplink_time, |registration| registration.max(client.last_uplink_time));
                Some(RadioStateInfo {
                    issi,
                    energy_saving_mode: client.energy_saving_mode as u8,
                    rssi_dbfs: client.last_rssi.filter(|value| value.is_finite()),
                    last_uplink_age_ms: now.saturating_duration_since(last_uplink).as_millis().min(u64::MAX as u128) as u64,
                    // Authentication gates and reauthentication holdoffs are not durable proof
                    // for this registration. A positive MsSecurity observation is separate.
                    authenticated: None,
                    registration_encrypted: client.ciphering_known.then_some(client.ciphering.is_some()),
                })
            })
            .collect();
        drop(state);
        radios.sort_unstable_by_key(|radio| radio.issi);
        sink.send(TelemetryEvent::RadioStateSnapshot { cell, generation, radios });
        self.radio_snapshot_last_emit = Some(now);
        self.radio_snapshot_generation = generation;
        self.radio_snapshot_dirty = false;
    }

    /// Rebuild StackState.ee_monitoring_windows from the live client registry. See the field doc
    /// in tetra_config StackState and `MmClientMgr::ee_monitoring_windows`.
    fn publish_monitoring_windows(&self) {
        let map: std::collections::HashMap<u32, (u8, u8, u8)> = self
            .client_mgr
            .ee_monitoring_windows()
            .map(|(issi, frame, mframe, cycle_len)| (issi, (frame, mframe, cycle_len)))
            .collect();
        self.config.state_write().ee_monitoring_windows = map;
    }

    fn emit_group_snapshots(&self, issi: u32) {
        let Some(sink) = &self.telemetry else {
            return;
        };
        let state = self.config.state_read();
        let gssis = state.subscribers.attached_groups_of(issi);
        let groups = state
            .subscribers
            .device_groups_of(issi)
            .into_iter()
            .map(|group| crate::net_telemetry::events::MsGroupInfo {
                gssi: group.gssi,
                mnemonic: group.mnemonic,
                attachment_mode: group.attachment_mode,
                is_dynamic: group.is_dynamic,
                is_attached: group.is_attached,
            })
            .collect();
        drop(state);
        sink.send(crate::net_telemetry::TelemetryEvent::MsGroupsSnapshot { issi, gssis });
        sink.send(crate::net_telemetry::TelemetryEvent::MsGroupCatalogSnapshot { issi, groups });
    }

    fn emit_dgna_status(&self, issi: u32, gssi: u32, attach: bool, accepted: bool, source: &str, detail: String) {
        let Some(sink) = &self.telemetry else {
            return;
        };
        sink.send(crate::net_telemetry::TelemetryEvent::DgnaStatus(
            crate::net_telemetry::events::DgnaStatusInfo {
                issi,
                gssi,
                attach,
                accepted,
                source: source.to_string(),
                detail,
            },
        ));
    }

    /// Decide which energy saving mode to grant an MS and compute its monitoring window.
    ///
    /// Per clause 16.7.1 NOTE 1 the BS may allocate a different mode than requested. We cap at
    /// Eg3 (~3 s max delay) to bound call-setup latency, and for any non-StayAlive grant derive
    /// the wake-up frame/multiframe from the ISSI so MSs are spread across monitoring slots.
    ///
    /// Used both by the initial location update (U-LOCATION-UPDATING-DEMAND) and by mid-session
    /// energy saving toggles (U-MM-STATUS / ChangeOfEnergySavingModeRequest) so the two paths
    /// behave identically.
    fn grant_energy_saving(issi: u32, requested: EnergySavingMode) -> EnergySavingInformation {
        let granted_esm = match requested {
            EnergySavingMode::StayAlive => EnergySavingMode::StayAlive,
            EnergySavingMode::Eg1 => EnergySavingMode::Eg1,
            EnergySavingMode::Eg2 => EnergySavingMode::Eg2,
            EnergySavingMode::Eg3 => EnergySavingMode::Eg3,
            // Cap Eg4-Eg7 to Eg3
            _ => EnergySavingMode::Eg3,
        };

        if granted_esm != requested {
            tracing::debug!("MS {} requested {:?}, capping to {:?}", issi, requested, granted_esm);
        }

        let (frame_number, multiframe_number) = match crate::mm::components::client_state::ee_cycle_frames(granted_esm) {
            None => (None, None), // StayAlive â€” no monitoring window
            Some(cycle) => {
                // Frame-based start point (ETSI EN 300 392-2 Table 23.9 / clause 23.7.6): the MS
                // wakes for one TDMA frame every `cycle` frames. Spread MSs across the cycle by
                // ISSI so they don't all wake in the same frame. The start point's absolute frame
                // index (m-1)*18+(f-1) must be â‰¡ phase (mod cycle); anchoring it in multiframe 1
                // yields a valid Frame Number (1..=18) and Multiframe Number (1..=60 â€” never the
                // StayAlive-reserved 0 the old `(issi/18)%cycle` formula produced).
                let phase = (issi % cycle as u32) as u8; // 0..cycle-1, â‰¤ 5 for capped Eg1..Eg3
                let frame_num = (phase % 18) + 1; // 1..=18
                let mframe_num = (phase / 18) + 1; // 1..=60 (== 1 for the supported cycles â‰¤ 6)
                tracing::info!(
                    "MS {} granted {:?}: frame-based cycle={} frames, start frame={} multiframe={}",
                    issi,
                    granted_esm,
                    cycle,
                    frame_num,
                    mframe_num
                );
                (Some(frame_num), Some(mframe_num))
            }
        };

        EnergySavingInformation {
            energy_saving_mode: granted_esm,
            frame_number,
            multiframe_number,
        }
    }

    /// Mirror the granted energy-economy cycle (in TDMA frames, `None` = StayAlive/always awake)
    /// into the shared subscriber registry, kept in lockstep with `set_client_energy_saving_mode`.
    /// The LLC reads it to size its acknowledged-mode ACK grace window to a radio that only wakes
    /// periodically, so a sleepy terminal's late BL-ACK is honoured instead of discarded.
    fn mirror_ee_cycle_to_registry(&self, issi: u32, esm: EnergySavingMode) {
        let cycle = crate::mm::components::client_state::ee_cycle_frames(esm);
        self.config.state_write().subscribers.set_ee_cycle_frames(issi, cycle);
    }

    /// Stun or unstun `issi`. The mark is set whether or not the radio is here, so a radio that
    /// turns up is not served; the PDU goes out only to a radio registered on this cell.
    fn do_ms_disable(&mut self, queue: &mut MessageQueue, issi: u32, disable: bool) {
        {
            let mut state = self.config.state_write();
            if disable {
                state.disabled_issis.insert(issi);
            } else {
                state.disabled_issis.remove(&issi);
            }
        }
        if self.client_mgr.get_client_by_issi(issi).is_none() {
            return;
        }
        let cfg = self.config.config();
        let mni = ((cfg.net.mcc as u32) << 14) | cfg.net.mnc as u32;
        let mut sdu = BitBuffer::new_autoexpand(64);
        if disable {
            d_disable_subscription(&mut sdu, mni, issi);
        } else {
            d_enable_subscription(&mut sdu, mni, issi);
        }
        sdu.seek(0);
        tracing::info!("MM: {} ISSI {}", if disable { "D-DISABLE (temporary) to" } else { "D-ENABLE to" }, issi);
        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: 0,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        });
    }

    fn rx_u_disable_status(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let pdu = match UDisableStatus::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => pdu,
            Err(e) => {
                tracing::warn!("Failed parsing UDisableStatus: {:?} {}", e, prim.sdu.dump_bin());
                return;
            }
        };
        let issi = prim.received_address.ssi;
        tracing::info!("MM: U-DISABLE STATUS from ISSI {}: {:?}", issi, pdu);
        if !(net_brew::is_active(&self.config) || net_brew::is_site_linked(&self.config)) {
            return;
        }
        queue.push_back(SapMsg {
            sap: Sap::Control,
            src: TetraEntity::Mm,
            dest: TetraEntity::Brew,
            msg: SapMsgInner::MsDisableReport {
                issi,
                disabled: pdu.subscription_status != 0 || pdu.equipment_status != 0,
                result: pdu.result,
            },
        });
    }

    fn rx_u_mm_status(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_u_mm_status");
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let pdu = match UMmStatus::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing UMmStatus: {:?} {}", e, prim.sdu.dump_bin());
                return;
            }
        };

        let issi = prim.received_address.ssi;
        let handle = prim.handle;

        let mut handled = false;
        match pdu.status_uplink {
            StatusUplink::ChangeOfEnergySavingModeRequest => {
                // Parse energy saving mode from the sub-PDU payload
                let esm = if let Some(dep_info) = pdu.status_uplink_dependent_information {
                    // First 3 bits of the dependent information contain the energy saving mode
                    let dep_len = pdu.status_uplink_dependent_information_len.unwrap_or(0);
                    if dep_len >= 3 {
                        let mode_val = dep_info >> (dep_len - 3);
                        EnergySavingMode::try_from(mode_val).unwrap_or(EnergySavingMode::StayAlive)
                    } else {
                        EnergySavingMode::StayAlive
                    }
                } else {
                    EnergySavingMode::StayAlive
                };

                tracing::info!("MS {} requested mid-session energy saving mode change to {:?}", issi, esm);

                // Grant the mode the same way the initial location update does, so toggling
                // energy economy on/off at the radio takes effect mid-session â€” both for actual
                // paging (monitoring window) and for the dashboard, which mirrors the granted
                // mode via the MsEnergySaving telemetry emitted by set_client_energy_saving_mode.
                // Without this the handler used to force StayAlive, so a re-activation never
                // reached the dashboard until the terminal fully re-registered (power-cycle).
                let esi = Self::grant_energy_saving(issi, esm);
                // If the client was concurrently removed (T351 second-expiry race), the
                // setters return ClientNotFound â€” log it so the silent no-op is at least
                // visible in the operator log rather than vanishing.
                if let Err(e) = self.client_mgr.set_client_energy_saving_mode(issi, esi.energy_saving_mode) {
                    tracing::debug!("MM: mid-session ESM update on ISSI {} skipped: {:?}", issi, e);
                }
                self.mirror_ee_cycle_to_registry(issi, esi.energy_saving_mode);
                if let Err(e) = self
                    .client_mgr
                    .set_client_monitoring_window(issi, esi.frame_number, esi.multiframe_number)
                {
                    tracing::debug!("MM: mid-session monitoring window update on ISSI {} skipped: {:?}", issi, e);
                }
                self.recovery_mark_dirty();

                Self::send_d_mm_status_energy_saving(queue, issi, handle, esi);
                handled = true;
            }
            StatusUplink::ChangeOfEnergySavingModeResponse => {
                // MS confirming a BS-initiated change
                let esm = if let Some(dep_info) = pdu.status_uplink_dependent_information {
                    let dep_len = pdu.status_uplink_dependent_information_len.unwrap_or(0);
                    if dep_len >= 3 {
                        let mode_val = dep_info >> (dep_len - 3);
                        EnergySavingMode::try_from(mode_val).unwrap_or(EnergySavingMode::StayAlive)
                    } else {
                        EnergySavingMode::StayAlive
                    }
                } else {
                    EnergySavingMode::StayAlive
                };

                tracing::info!("MS {} energy saving mode change response: {:?}", issi, esm);
                let _ = self.client_mgr.set_client_energy_saving_mode(issi, esm);
                self.mirror_ee_cycle_to_registry(issi, esm);
                self.recovery_mark_dirty();
                handled = true;
            }
            StatusUplink::DualWatchModeRequest
            | StatusUplink::TerminatingDualWatchModeRequest
            | StatusUplink::ChangeOfDualWatchModeResponse
            | StatusUplink::StartOfDirectModeOperation
            | StatusUplink::MsFrequencyBandsInformation
            | StatusUplink::RequestToStartDmGatewayOperation
            | StatusUplink::RequestToContinuedmGatewayOperation
            | StatusUplink::RequestToStopDmGatewayOperation
            | StatusUplink::RequestToAddDmMsAddresses
            | StatusUplink::RequestToRemoveDmMsAddresses
            | StatusUplink::RequestToReplaceDmMsAddresses
            | StatusUplink::AcceptanceToRemovalOfDmMsAddresses
            | StatusUplink::AcceptanceToChangeRegistrationLabel
            | StatusUplink::AcceptanceToStopDmGatewayOperation => {
                unimplemented_log!("{:?}", pdu.status_uplink)
            }
            _ => {
                // Status types we don't handle (e.g. NetworkOrUserSpecific*, reserved
                // values). This is a valid-but-unsupported PDU, not a code bug, so log it
                // as unimplemented rather than asserting â€” assert_warn made it look like
                // an internal fault in the operator's logs. handled stays false, so we
                // still reply with "function not supported" below.
                unimplemented_log!("Unhandled UMmStatus type {:?}", pdu.status_uplink);
            }
        }

        if !handled {
            // A fairly untested, best-effort way of sending a PDU not supported error back
            // Note that an MS is not required to really do anything with this message.
            let (sapmsg, debug_str) = make_ul_mm_pdu_function_not_supported(
                handle,
                MmPduTypeUl::UMmStatus,
                Some((6, pdu.status_uplink.into())),
                prim.received_address,
            );
            tracing::debug!("-> {}", debug_str);
            queue.push_back(sapmsg);
        }
    }

    /// AIE mixed cell: drop attach requests for groups of the other encryption mode, so a clear
    /// radio never joins an encrypted group or the reverse. Detach requests always pass.
    /// Use the negotiated ciphering mode for group eligibility while a registration transition
    /// is pending. The live subscriber/client ciphering state is deliberately not committed here;
    /// that still waits for the required LLC ACK (and, when requested, group-report completion).
    fn effective_group_attach_encrypted(&self, issi: u32) -> bool {
        self.pending_ciphering
            .get(&issi)
            .map(|pending| pending.ciphering.is_some())
            .unwrap_or_else(|| self.config.state_read().subscribers.encrypted(issi).unwrap_or(false))
    }

    fn aie_filter_group_attach(&self, issi: u32, encrypted: bool, giu: Vec<GroupIdentityUplink>) -> Vec<GroupIdentityUplink> {
        let cfg = self.config.config();
        let aie = crate::aie::effective(&cfg);
        giu.into_iter()
            .filter(|g| {
                let ok = g.group_identity_detachment_uplink.is_some()
                    || g.gssi.is_none_or(|gssi| crate::aie::may_use_group(aie, encrypted, gssi));
                if !ok {
                    tracing::info!(
                        "MM: ISSI {} ({}) may not attach GSSI {:?}: group of the other encryption mode",
                        issi,
                        if encrypted { "encrypted" } else { "clear" },
                        g.gssi
                    );
                }
                ok
            })
            .collect()
    }

    /// Who may attach which group (Brew server rules, `group-access`): splits the requested
    /// attachments into the admitted ones (and every detachment) and, for each group the radio
    /// may not attach, a refusal entry for the acknowledgement. ETSI TS 100 392-2 clause 16.8.2:
    /// the acknowledgement "shall indicate those group identities which were not accepted with a
    /// rejection reason in the group identity detachment downlink"; the reason is "Temporary 1
    /// detachment" (table 16.52, values network dependent), not "Permanent": the rules can change
    /// and an MS should not retry a permanently detached group.
    fn group_access_split(&self, issi: u32, giu: Vec<GroupIdentityUplink>) -> (Vec<GroupIdentityUplink>, Vec<GroupIdentityDownlink>) {
        let state = self.config.state_read();
        // A visitor from the server's own network is named by its home ISSI in the server's
        // rules; during its registration it is not yet in the shared visitor table.
        let server = state.multi_network.server.as_ref().map(|(this, _)| *this);
        let visitor = self.visitors.get(issi).is_some();
        let rule_issi = match self.visitors.get(issi) {
            Some(v) if Some(v.mni) == server => v.issi,
            _ => issi,
        };
        let mut refused = Vec::new();
        let admitted = giu
            .into_iter()
            .filter(|g| {
                let Some(gssi) = g.gssi else { return true };
                let unlisted = !visitor && state.group_unlisted(gssi);
                if g.group_identity_detachment_uplink.is_some() || (!unlisted && state.brew_group_access.get(&gssi).is_none_or(|a| a.may_join(rule_issi))) {
                    return true;
                }
                if unlisted {
                    tracing::info!("MM: ISSI {} may not attach GSSI {} (managed talkgroups, not listed), refused", issi, gssi);
                } else {
                    tracing::info!("MM: ISSI {} may not attach GSSI {} (group-access), refused", issi, gssi);
                }
                refused.push(GroupIdentityDownlink {
                    group_identity_attachment: None,
                    group_identity_detachment_uplink: Some(GROUP_DETACHMENT_TEMPORARY_1),
                    gssi: Some(gssi),
                    address_extension: None,
                    vgssi: None,
                });
                false
            })
            .collect();
        (admitted, refused)
    }

    /// A visitor's group identity uplink (clause 16.8.7) in this station's group ids: a group
    /// of this network keeps its GSSI (GIAT 0, or GIAT 1 with this network's MNI); a group of
    /// the visitor's home network named by GSSI + address extension (GIAT 1) gets a (V)GSSI
    /// (allocated on attachment); a (V)GSSI (GIAT 2) stands for itself. Where the Brew server
    /// takes this cell's network as its own (`same_network`), group g of the server's network
    /// is this cell's group g: its (V)GSSI is the GSSI g, so the visitor and the radios of
    /// this cell are in one group (EN 300 392-1 clause 7.2.2: the visited network exchanges
    /// the (V)GSSI; one SSI stands for one group here, clause 7.2.3). The map remembers how
    /// each group was named so the downlink answers in the form the clause asks for. Groups of
    /// a third network and unknown (V)GSSIs are left out (logged). Radios of this network are
    /// passed through unchanged.
    fn localize_group_uplink(
        &mut self,
        issi: u32,
        giu: Vec<GroupIdentityUplink>,
    ) -> (Vec<GroupIdentityUplink>, HashMap<u32, GroupForm>) {
        let mut forms = HashMap::new();
        let Some(home) = self.visitors.get(issi).map(|v| v.mni) else {
            return (giu, forms);
        };
        let cfg = self.config.config();
        let own = Mni { mcc: cfg.net.mcc, mnc: cfg.net.mnc };
        let same = self.config.state_read().multi_network.same_network(own);
        let mut out = Vec::with_capacity(giu.len());
        for mut g in giu {
            let detach = g.group_identity_detachment_uplink.is_some();
            match (g.gssi, g.address_extension, g.vgssi) {
                // Named as this cell's group: that is how later downlinks name it too.
                (Some(gssi), None, None) => self.visitors.set_shared(issi, gssi, false),
                (Some(gssi), Some(ext), None) => {
                    let mni = Mni::from_address_extension(ext as u64);
                    if mni == own {
                        self.visitors.set_shared(issi, gssi, false);
                        g.address_extension = None;
                    } else if mni == home && same == Some(mni) {
                        self.visitors.set_shared(issi, gssi, !detach);
                        forms.insert(gssi, GroupForm::Home { mni, gssi });
                        g.address_extension = None;
                    } else if mni == home {
                        let vgssi = if detach {
                            self.visitors.known_vgssi(mni, gssi)
                        } else {
                            let client_mgr = &self.client_mgr;
                            self.visitors
                                .vgssi_for(&cfg.multi_network, mni, gssi, |v| client_mgr.client_is_known(v))
                        };
                        let Some(vgssi) = vgssi else {
                            tracing::warn!("MM: visitor {} group {}:{} has no (V)GSSI — skipped", issi, mni, gssi);
                            continue;
                        };
                        self.config.state_write().multi_network.groups.insert(vgssi, (mni, gssi));
                        forms.insert(vgssi, GroupForm::Home { mni, gssi });
                        g.gssi = Some(vgssi);
                        g.address_extension = None;
                    } else {
                        tracing::info!("MM: visitor {} names group {}:{} of a third network — skipped", issi, mni, gssi);
                        continue;
                    }
                }
                (None, None, Some(vgssi)) => {
                    if self.visitors.home_group_of(issi, vgssi).is_none() {
                        tracing::info!("MM: visitor {} names unknown (V)GSSI {} — skipped", issi, vgssi);
                        continue;
                    }
                    if detach {
                        self.visitors.set_shared(issi, vgssi, false);
                    }
                    forms.insert(vgssi, GroupForm::Vgssi);
                    g.gssi = Some(vgssi);
                    g.vgssi = None;
                }
                _ => {
                    tracing::info!("MM: visitor {} sent a group identity uplink without a valid address — skipped", issi);
                    continue;
                }
            }
            out.push(g);
        }
        (out, forms)
    }

    /// Puts a visitor's home groups back into the address form of clause 16.8.7 in a group
    /// identity downlink: (V)GSSI alone (GIAT 2) when the uplink named it so, GSSI + address
    /// extension (GIAT 1) for a refused GIAT 1 attachment, else GSSI + address extension +
    /// (V)GSSI (GIAT 3). Groups of this network stay GIAT 0.
    fn address_groups_for(&self, issi: u32, gids: &mut [GroupIdentityDownlink], forms: &HashMap<u32, GroupForm>, accepted: bool) {
        if !self.visitors.is_visitor(issi) {
            return;
        }
        for gid in gids.iter_mut() {
            let Some(local) = gid.gssi else { continue };
            let (mni, gssi) = match forms.get(&local) {
                Some(GroupForm::Vgssi) => {
                    gid.gssi = None;
                    gid.address_extension = None;
                    gid.vgssi = Some(local);
                    continue;
                }
                // Named in this request: answered as the home group it was named as.
                Some(GroupForm::Home { mni, gssi }) => (*mni, *gssi),
                None => match self.visitors.home_group_of(issi, local) {
                    Some(home) => home,
                    None => continue,
                },
            };
            if !accepted && forms.contains_key(&local) {
                gid.gssi = Some(gssi);
                gid.address_extension = Some(mni.address_extension());
                gid.vgssi = None;
            } else {
                gid.gssi = Some(gssi);
                gid.address_extension = Some(mni.address_extension());
                gid.vgssi = Some(local);
            }
        }
    }

    /// A refused group is not kept as one the visitor has on the cell's own GSSI.
    fn forget_refused_shared(&mut self, issi: u32, refused: &[GroupIdentityDownlink]) {
        for local in refused.iter().filter_map(|g| g.gssi) {
            self.visitors.set_shared(issi, local, false);
        }
    }

    /// Answer a U-ATTACH/DETACH GROUP IDENTITY from a radio without a current registration
    /// (unknown, or dropped by the presence check).
    ///
    /// The request is not processed, so it must not be acknowledged: an acknowledgement
    /// that lists no group tells the MS every requested group was accepted (TS 100 392-2
    /// clause 16.8.2 and annex G rules 7 and 8), while the station attached none. The SwMI
    /// initiates registration instead (clause 16.4.3), which overrides the request (clause
    /// 16.8.6). The clause does not make the MS repeat it, so for a radio whose groups the
    /// station still holds the change is noted as owed and the groups are fetched when the
    /// registration has completed. An unknown radio is asked for its group report with the
    /// registration command itself, as before.
    ///
    /// One command per attempt: the uplink burst that carried the request has normally
    /// triggered it already (`maybe_reactive_recovery`), and a radio that repeats its request
    /// gets the next one when that cooldown has lapsed.
    fn request_registration_for_group_update(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32) {
        // A (V)ASSI is never one of this network's ISSIs: keep the plain refusal, the radio
        // has to migrate again (clause 16.4.1.1 b)) and cannot be commanded to re-register.
        if self.visitors.is_visitor(issi) || self.config.config().multi_network.is_vassi(issi) {
            tracing::info!("MM: group update from unregistered visitor {}; refused", issi);
            self.send_d_attach_detach_ack_reject(queue, issi, handle);
            return;
        }
        let known = self.client_mgr.client_is_known(issi);
        if known {
            let now = Instant::now();
            self.group_change_owed.retain(|_, at| now.duration_since(*at) < GROUP_CHANGE_OWED_WINDOW);
            self.group_change_owed.insert(issi, now);
        }
        tracing::info!(
            "MM: group update from unregistered ISSI {}; registration first{}",
            issi,
            if known { ", groups are fetched after it" } else { "" }
        );
        // The held registration has to finish first; its accept answers the radio.
        if self.auth_pending.get(&issi).is_some_and(|pending| {
            pending.held.is_some() && pending.started.elapsed() < T354
        }) || self.auth_result_pending.get(&issi).is_some_and(|p| p.started.elapsed() < T354)
           || self.auth_ack_pending.get(&issi).is_some_and(|(p, _)| p.started.elapsed() < T354) {
            return;
        }
        self.maybe_reactive_recovery(queue, issi);
        // Reactive recovery can be switched off or limited to an allowlist. A radio the station
        // knows still has to be told that it is not registered, or its request stays unanswered.
        let cooldown = std::time::Duration::from_secs(self.config.config().recovery.reactive_cooldown_secs);
        let commanded = self.reactive_recovery_cooldown.get(&issi).is_some_and(|at| at.elapsed() < cooldown);
        if known && !commanded && !self.recovery_attempts.contains_key(&issi) {
            let now = std::time::Instant::now();
            self.reactive_recovery_cooldown.insert(issi, now);
            if let Some(receipt) = self.send_registration_check(queue, issi, true) {
                self.client_mgr.queue_registration_command(issi, now);
                self.registration_probe_receipts.insert(issi, receipt);
            }
        }
    }

    /// The registration of a radio that owed a group change has completed (its accept is
    /// queued). A radio that sent its groups with the registration is up to date; any other is
    /// asked for its group report (clause 16.8.3).
    fn fetch_owed_group_change(&mut self, queue: &mut MessageQueue, issi: u32, groups_with_registration: bool) {
        let Some(owed_at) = self.group_change_owed.remove(&issi) else {
            return;
        };
        if groups_with_registration || owed_at.elapsed() >= GROUP_CHANGE_OWED_WINDOW {
            return;
        }
        tracing::info!("MM: ISSI {} registered after a deferred group update; requesting its group report", issi);
        self.group_report_requested_at.insert(issi, std::time::Instant::now());
        self.mark_group_report_pending(issi);
        self.send_d_group_report_request(queue, issi);
    }

    fn rx_u_attach_detach_group_identity(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_u_attach_detach_group_identity");
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let issi = prim.received_address.ssi;

        let pdu = match UAttachDetachGroupIdentity::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!(
                    "Failed parsing UAttachDetachGroupIdentity: {:?} {}",
                    e,
                    prim.sdu.dump_bin()
                );
                // MXP600 often re-sends the full scan list in a follow-up U-ATTACH that
                // exceeds the uplink TM-SDU and arrives truncated. If we still hold the
                // ACK-capped remainder from the previous PDU, push it via SwMI D-ATTACH.
                if let Some(rem) = self.attach_overflow_remainder.remove(&issi) {
                    if !rem.is_empty() {
                        let gssis: Vec<u32> = rem.iter().filter_map(|g| g.gssi).collect();
                        tracing::warn!(
                            "ISSI {} U-ATTACH parse failed with {} stashed overflow group(s) {:?} — SwMI D-ATTACH remainder",
                            issi,
                            gssis.len(),
                            gssis
                        );
                        self.swmi_attach_overflow_remainder(queue, issi, &rem);
                        self.group_report_requested_at.remove(&issi);
                    }
                }
                return;
            }
        };

        // Access control: apply the same [security] issi_whitelist gate as registration
        // (rx_u_location_update_demand). Without this, an unknown ISSI can self-register
        // via the group-attach path below, bypassing the whitelist and growing the client
        // registry without bound.
        if !self.issi_allowed(issi) {
            tracing::warn!("MM: ISSI {} not in whitelist, rejecting group attach/detach", issi);
            self.send_d_attach_detach_ack_reject(queue, issi, prim.handle);
            return;
        }

        // A group report cannot establish registration or bypass authentication.
        // Ask an unknown/expired subscriber to finish registration first.
        if !self.client_mgr.client_is_known(issi) || !self.config.state_read().subscribers.is_registered(issi) {
            let handle = prim.handle;
            self.request_registration_for_group_update(queue, issi, handle);
            return;
        }

        // A completion marker may arrive without group_identity_uplink. Capture it
        // before the no-groups ACK path returns, and gate ciphering on that ACK.
        let group_report_complete = pdu
            .group_report_response
            .as_ref()
            .is_some_and(|grr| group_report_response_is_complete(grr.len, grr.data));
        let group_report_tx_reporter = if group_report_complete {
            self.prepare_group_report_completion(issi)
        } else {
            None
        };

        // Check if we can satisfy this request, print unsupported stuff
        if !Self::feature_check_u_attach_detach_group_identity(&pdu) {
            if pdu.group_identity_attach_detach_mode {
                self.reconcile_group_replacement(queue, issi, &[]);
            }
            // group_identity_uplink missing â€” terminal is sending a group report response
            // without requesting any group changes. Send ACK with current groups so
            // terminal knows it's affiliated and can use PTT.
            tracing::info!(
                "UAttachDetachGroupIdentity from {} has no uplink groups â€” sending ACK with current groups",
                issi
            );
            let current_groups: Vec<u32> = self
                .client_mgr
                .get_client_by_issi(issi)
                .map(|c| c.groups.iter().copied().collect())
                .unwrap_or_default();
            self.send_d_attach_detach_ack(
                queue,
                issi,
                prim.handle,
                &current_groups,
                group_report_tx_reporter,
            );
            return;
        }

        // ETSI EN 300 392-2 §16.9.2.2: the ACK PDU travels in a single TM-SDU
        // and there is no MM-level segmentation. Empirically MXP600 and MTP3550
        // start losing the ACK around 12-15 GroupIdentityDownlink entries —
        // the PDU exceeds what fits in a FACCH/SACCH burst, the MS times out, and on
        // subsequent retries it eventually de-registers ("Unit not attached").
        //
        // We have to cap the request *before* affiliating on the BS side. A previous
        // version of this code affiliated everything and then truncated only the ACK
        // response — that desynced the MS and the BS: the BS thought N groups were
        // active, but the MS only saw confirmations for the first 12. Inbound calls
        // on the un-confirmed groups would deliver to the BS but never notify the MS
        // (FH-BUG-022 reopened, FH-BUG-025). Now the BS only affiliates what it can
        // confirm.
        //
        // When the MS stuffs more than MAX_GROUPS_PER_ATTACH into one U-ATTACH (e.g.
        // CPS scan list >12), it typically does *not* retry on its own. ETSI §16.8.3
        // defines the SwMI-initiated group report: after ACK of the first PDU, we
        // request a group report so the MS re-affiliates in multipacket form
        // (detach-all + amendments, ACK between each, last with report complete).
        const MAX_GROUPS_PER_ATTACH: usize = 12;
        // feature_check_u_attach_detach_group_identity above guarantees this is Some,
        // but use let-else instead of .unwrap() so a future refactor that loosens that
        // check doesn't crash the MM worker on a malformed PDU.
        let Some(giu) = pdu.group_identity_uplink else {
            tracing::warn!("rx_u_attach_detach_group_identity: group_identity_uplink missing after feature_check; ignoring");
            return;
        };
        let (giu, forms) = self.localize_group_uplink(issi, giu);
        // The terminal is reporting groups under the ciphering mode negotiated in its
        // location update. Use that pending mode for AIE eligibility, without committing
        // the mode to live subscriber state before the final report ACK.
        let encrypted = self.effective_group_attach_encrypted(issi);
        let giu = self.aie_filter_group_attach(issi, encrypted, giu);
        let (giu, mut refused_gid) = self.group_access_split(issi, giu);
        let requested_n = giu.len();
        let (giu_clamped, dropped_giu) = if requested_n > MAX_GROUPS_PER_ATTACH {
            let (head, tail) = giu.split_at(MAX_GROUPS_PER_ATTACH);
            (head.to_vec(), tail.to_vec())
        } else {
            (giu, Vec::new())
        };
        let dropped = dropped_giu.len();

        if pdu.group_identity_attach_detach_mode {
            tracing::debug!(
                "ISSI {} U-ATTACH detach-all + {} group IE(s){}",
                issi,
                requested_n,
                if dropped > 0 {
                    format!(" (ACK will cover first {MAX_GROUPS_PER_ATTACH})")
                } else {
                    String::new()
                }
            );
        } else if dropped > 0 || self.group_report_requested_at.contains_key(&issi) {
            tracing::info!(
                "ISSI {} U-ATTACH amendment: {} group IE(s){}",
                issi,
                requested_n,
                if dropped > 0 {
                    format!(", capped to {MAX_GROUPS_PER_ATTACH} for ACK")
                } else {
                    String::new()
                }
            );
        }

        let mut report_not_complete = false;
        // Set when this PDU completes a group report that *we* requested (§16.8.3). If it still
        // overflows the ACK cap, the MS will not multipacket: asking again only makes it resend
        // the same full list (seen with two radios, ~2 requests/s without end).
        let mut answered_report_request = false;
        if let Some(ref grr) = pdu.group_report_response {
            // ETSI EN 300 392-2 §16.10.27a: value 0 = complete; value 1 is reserved.
            let complete = group_report_response_is_complete(grr.len, grr.data);
            report_not_complete = !complete;
            tracing::info!(
                "ISSI {} group report response: {} (data={:#x}, len={})",
                issi,
                if complete { "complete" } else { "not complete" },
                grr.data,
                grr.len
            );
            if complete {
                answered_report_request = self
                    .group_report_requested_at
                    .remove(&issi)
                    .is_some_and(|at| at.elapsed() < GROUP_REPORT_REQUEST_COOLDOWN);
                self.attach_overflow_remainder.remove(&issi);
            }
        }

        // Detach-all mode (table 16.49): only the groups missing from the new list are detached.
        if pdu.group_identity_attach_detach_mode {
            self.reconcile_group_replacement(queue, issi, &giu_clamped);
        }

        // Try to attach to requested groups, and retrieve list of accepted GroupIdentityDownlink elements
        let mut accepted_gid = self.try_attach_detach_groups(queue, issi, &giu_clamped);
        // Groups refused by the group-access rules: listed with their reason (clause 16.8.2) and
        // "at least one attachment/detachment rejected" (table 16.44).
        let any_refused = !refused_gid.is_empty();
        self.address_groups_for(issi, &mut accepted_gid, &forms, true);
        self.forget_refused_shared(issi, &refused_gid);
        self.address_groups_for(issi, &mut refused_gid, &forms, false);
        accepted_gid.extend(refused_gid);

        // Group affiliations changed — persist for restart recovery (debounced).
        self.recovery_mark_dirty();

        // Build reply PDU
        let pdu_response = DAttachDetachGroupIdentityAcknowledgement {
            group_identity_accept_reject: u8::from(any_refused),
            reserved: false,                 // TODO FIXME Guessed proper value of reserved field
            proprietary: None,
            group_identity_downlink: Some(accepted_gid),
            group_identity_security_related_information: None,
        };

        // Write to PDU
        let mut sdu = BitBuffer::new_autoexpand(32);
        pdu_response.to_bitbuf(&mut sdu).unwrap(); // We want to know when this happens
        sdu.seek(0);
        tracing::debug!("-> {:?} sdu {}", pdu_response, sdu.dump_bin());

        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: prim.handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: self.registration_encryption.get(&issi).copied(),
                is_null_pdu: false,
                tx_reporter: group_report_tx_reporter,
            }),
        };
        queue.push_back(msg);

        // After ACK of a capped attach: §16.8.3 group report, or SwMI amend of the
        // remainder if the MS is already mid-report / failed to multipacket cleanly.
        if !dropped_giu.is_empty() {
            self.handle_attach_overflow_after_ack(
                queue,
                issi,
                requested_n,
                &dropped_giu,
                MAX_GROUPS_PER_ATTACH,
                report_not_complete,
                answered_report_request,
            );
        } else {
            self.attach_overflow_remainder.remove(&issi);
        }
    }

    /// After a capped U-ATTACH ACK:
    /// - Fresh overstuff → SwMI group report (§16.8.3) and stash the discarded IEs.
    /// - MS already mid-report (`report not complete`) or still overstuffs after a report →
    ///   SwMI D-ATTACH of the remainder (§16.8.1). Re-requesting report makes MXP600
    ///   re-send the full scan list in a PDU that truncates on the uplink.
    ///   `answered_report_request`: this PDU is the "complete" answer to our own request;
    ///   the caller has already cleared `group_report_requested_at`, so it is passed in.
    fn handle_attach_overflow_after_ack(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        requested_n: usize,
        dropped_giu: &[GroupIdentityUplink],
        max_per_pdu: usize,
        report_not_complete: bool,
        answered_report_request: bool,
    ) {
        let dropped = dropped_giu.len();
        let now = std::time::Instant::now();
        let report_pending = self
            .group_report_requested_at
            .get(&issi)
            .copied()
            .is_some_and(|at| now.duration_since(at) < GROUP_REPORT_REQUEST_COOLDOWN);

        self.attach_overflow_remainder
            .insert(issi, dropped_giu.to_vec());

        if report_not_complete || report_pending || answered_report_request {
            tracing::warn!(
                "ISSI {} attach overflow: {} groups beyond ACK cap {} (requested {}) — {} → SwMI D-ATTACH of remainder (ETSI §16.8.1 fallback)",
                issi,
                dropped,
                max_per_pdu,
                requested_n,
                if report_not_complete {
                    "MS report not complete but PDU overstuffed"
                } else {
                    "MS did not multipacket after SwMI group report"
                }
            );
            self.swmi_attach_overflow_remainder(queue, issi, dropped_giu);
            self.attach_overflow_remainder.remove(&issi);
            self.group_report_requested_at.remove(&issi);
            return;
        }

        tracing::info!(
            "ISSI {} attach overflow: {} groups beyond ACK cap {} (requested {}) → SwMI group report requested (ETSI §16.8.3); remainder stashed for fallback",
            issi,
            dropped,
            max_per_pdu,
            requested_n
        );
        self.group_report_requested_at.insert(issi, now);
        self.mark_group_report_pending(issi);
        self.send_d_group_report_request(queue, issi);
    }

    /// Affiliate the overflow tail on the BS and push a SwMI-initiated D-ATTACH/DETACH
    /// GROUP IDENTITY (amend, ack requested) so the MS can pick up groups that did not
    /// fit in the U-ATTACH ACK. Used only after §16.8.3 multipacket failed.
    fn swmi_attach_overflow_remainder(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        dropped_giu: &[GroupIdentityUplink],
    ) {
        let attach_tail: Vec<GroupIdentityUplink> = dropped_giu
            .iter()
            .filter(|g| g.class_of_usage.is_some() && g.gssi.is_some())
            .cloned()
            .collect();
        if attach_tail.is_empty() {
            tracing::debug!(
                "ISSI {} overflow remainder has no attach IEs — nothing to SwMI-push",
                issi
            );
            return;
        }

        let gssis: Vec<u32> = attach_tail.iter().filter_map(|g| g.gssi).collect();
        tracing::info!(
            "ISSI {} SwMI D-ATTACH remainder ({} group(s)): {:?}",
            issi,
            gssis.len(),
            gssis
        );

        let mut accepted = self.try_attach_detach_groups(queue, issi, &attach_tail);
        self.address_groups_for(issi, &mut accepted, &HashMap::new(), true);
        self.recovery_mark_dirty();
        if accepted.is_empty() {
            tracing::warn!("ISSI {} SwMI remainder attach produced no accepted groups", issi);
            return;
        }

        let pdu = DAttachDetachGroupIdentity {
            group_identity_report: false,
            group_identity_acknowledgement_request: true,
            // Amend — do not wipe the 12 already ACKed.
            group_identity_attach_detach_mode: false,
            proprietary: None,
            group_report_response: None,
            group_identity_downlink: Some(accepted),
            group_identity_security_related_information: None,
        };

        let mut sdu = BitBuffer::new_autoexpand(32);
        if pdu.to_bitbuf(&mut sdu).is_err() {
            tracing::error!(
                "MM: failed serializing SwMI D-ATTACH remainder for ISSI {}",
                issi
            );
            return;
        }
        sdu.seek(0);
        tracing::debug!(
            "-> DAttachDetachGroupIdentity (SwMI remainder amend) issi={} sdu {}",
            issi,
            sdu.dump_bin()
        );

        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: 0,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: self.registration_encryption.get(&issi).copied(),
                is_null_pdu: false,
                tx_reporter: None,
            }),
        });
    }

    /// Build and queue a SwMI-initiated group report request (ETSI EN 300 392-2 §16.8.3):
    /// D-ATTACH/DETACH GROUP IDENTITY with *group report* = requested, acknowledgement
    /// *not* requested, and no group identity downlink. The MS shall then report/re-attach
    /// its groups, possibly across multiple U-ATTACH PDUs.
    fn send_d_group_report_request(&self, queue: &mut MessageQueue, issi: u32) {
        let pdu = DAttachDetachGroupIdentity {
            group_identity_report: true,
            group_identity_acknowledgement_request: false,
            // Ignored by the MS when group_identity_report is set (ETSI §16.8.3).
            group_identity_attach_detach_mode: false,
            proprietary: None,
            group_report_response: None,
            // Shall not be present for a group report request.
            group_identity_downlink: None,
            group_identity_security_related_information: None,
        };

        let mut sdu = BitBuffer::new_autoexpand(16);
        if pdu.to_bitbuf(&mut sdu).is_err() {
            tracing::error!(
                "MM: failed serializing D-ATTACH group report request for ISSI {}",
                issi
            );
            return;
        }
        sdu.seek(0);
        tracing::debug!(
            "-> DAttachDetachGroupIdentity (group report request) issi={} sdu {}",
            issi,
            sdu.dump_bin()
        );

        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: 0, // unsolicited SwMI-initiated
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: self.registration_encryption.get(&issi).copied(),
                is_null_pdu: false,
                tx_reporter: None,
            }),
        });
    }

    fn rx_lmm_mle_unitdata_ind(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        // unimplemented_log!("rx_lmm_mle_unitdata_ind for MM component");
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let Some(bits) = prim.sdu.peek_bits(4) else {
            tracing::warn!("insufficient bits: {}", prim.sdu.dump_bin());
            return;
        };

        let Ok(pdu_type) = MmPduTypeUl::try_from(bits) else {
            tracing::warn!("invalid pdu type: {} in {}", bits, prim.sdu.dump_bin());
            return;
        };

        match pdu_type {
            MmPduTypeUl::UAuthentication => self.rx_u_authentication(queue, message),
            MmPduTypeUl::UItsiDetach => self.rx_u_itsi_detach(queue, message),
            MmPduTypeUl::ULocationUpdateDemand => self.rx_u_location_update_demand(queue, message),
            MmPduTypeUl::UMmStatus => self.rx_u_mm_status(queue, message),
            MmPduTypeUl::UCkChangeResult => unimplemented_log!("UCkChangeResult"),
            MmPduTypeUl::UOtar => self.rx_u_otar(queue, message),
            MmPduTypeUl::UInformationProvide => unimplemented_log!("UInformationProvide"),
            MmPduTypeUl::UAttachDetachGroupIdentity => self.rx_u_attach_detach_group_identity(queue, message),
            MmPduTypeUl::UAttachDetachGroupIdentityAcknowledgement => self.rx_u_attach_detach_group_identity_ack(queue, message),
            MmPduTypeUl::UTeiProvide => self.rx_u_tei_provide(queue, message),
            MmPduTypeUl::UDisableStatus => self.rx_u_disable_status(queue, message),
            MmPduTypeUl::MmPduFunctionNotSupported => unimplemented_log!("MmPduFunctionNotSupported"),
        };
    }

    /// Preserve groups repeated in a replacement report. Emitting detach+attach for
    /// the same GSSI can make CMCE release a live call between the two events.
    fn reconcile_group_replacement(&mut self, queue: &mut MessageQueue, issi: u32, requested: &[GroupIdentityUplink]) {
        let retained: HashSet<u32> = requested.iter().filter(|g| {
            g.group_identity_detachment_uplink.is_none() && g.address_extension.is_none() && g.vgssi.is_none()
        }).filter_map(|g| g.gssi).collect();
        let removed: Vec<u32> = self.client_mgr.get_client_by_issi(issi).map(|c| {
            c.groups.iter().copied().filter(|g| !retained.contains(g)).collect()
        }).unwrap_or_default();
        let changes: Vec<_> = removed.into_iter().map(|gssi| GroupIdentityUplink {
            class_of_usage: None, group_identity_detachment_uplink: Some(0),
            gssi: Some(gssi), address_extension: None, vgssi: None,
        }).collect();
        self.try_attach_detach_groups(queue, issi, &changes);
    }

    fn try_attach_detach_groups(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        giu_vec: &Vec<GroupIdentityUplink>,
    ) -> Vec<GroupIdentityDownlink> {
        let mut accepted_groups = Vec::new();
        let mut aff_groups = Vec::new();
        let mut deaff_groups = Vec::new();
        let mut reattached_groups = Vec::new();

        for giu in giu_vec.iter() {
            // Currently only address_type=0 (plain GSSI) is implemented. Anything else
            // (vgssi, address extension, missing gssi) is unsupported â€” log and skip.
            let Some(gssi) = giu.gssi else {
                unimplemented_log!("GroupIdentityUplink without gssi field");
                continue;
            };
            if giu.vgssi.is_some() || giu.address_extension.is_some() {
                unimplemented_log!("Only support GroupIdentityUplink with address_type 0");
                continue;
            }

            let is_detach = giu.group_identity_detachment_uplink.is_some();

            if is_detach {
                match self.client_mgr.client_group_attach(issi, gssi, false) {
                    Ok(changed) => {
                        if changed {
                            self.config.state_write().subscribers.deaffiliate(issi, gssi);
                            deaff_groups.push(gssi);
                        }
                        let gid = GroupIdentityDownlink {
                            group_identity_attachment: None,
                            group_identity_detachment_uplink: giu.group_identity_detachment_uplink,
                            gssi: Some(gssi),
                            address_extension: None,
                            vgssi: None,
                        };
                        accepted_groups.push(gid);
                    }
                    Err(ClientMgrErr::ClientNotFound { .. }) => {
                        tracing::debug!("Group detach for ISSI {} gssi={} skipped: client no longer registered", issi, gssi);
                    }
                    Err(e) => {
                        tracing::warn!("Failed detaching MS {} from group {}: {:?}", issi, gssi, e);
                    }
                }
            } else {
                match self.client_mgr.client_group_attach(issi, gssi, true) {
                    Ok(changed) => {
                        // A presence timeout removes the shared registry while MM
                        // keeps its group history. Restore both views on return.
                        if changed || !self.config.state_read().subscribers.attached_groups_of(issi).contains(&gssi) {
                            self.config.state_write().subscribers.affiliate(issi, gssi);
                            aff_groups.push(gssi);
                        } else {
                            reattached_groups.push(gssi);
                        }
                        // We have added the client to this group. Add an entry to the downlink response.
                        //
                        // group_identity_attachment_lifetime values (ETSI EN 300 392-2 Â§16.10.19):
                        //   0 = Attachment not needed â†’ MS keeps the group attached indefinitely
                        //                                until an explicit detach. This is what we want
                        //                                for scan lists / persistent group attachments.
                        //   1 = Attachment required for the next ITSI attach â†’ MS re-affiliates on next
                        //                                ITSI attach (rare event: reboot, cell reselect).
                        //   2 = Attachment not allowed for next ITSI attach â†’ SwMI denies.
                        //   3 = Attachment required for next location update â†’ MS re-affiliates at every
                        //                                LU (every few minutes), generating churn.
                        //
                        // We previously used 1 with a "good default" comment, but that interacted badly
                        // with Motorola MTP-series radios in scan-list mode: those radios send the scan
                        // list incrementally (2 GSSIs at a time, with one anchor + one new GSSI), and
                        // expect the BS-side affiliation to persist between batches. With lifetime=1 the
                        // MS internally drops the affiliation a few minutes later ("5-minute timer" per
                        // dk5ras), then PTT fails with "Unit not attached" until the user changes GSSI.
                        // Lifetime=0 makes the attachment persistent on the MS side â€” matching the BS
                        // side which already keeps affiliations across attach cycles â€” and resolves
                        // FH-BUG-022.
                        let gid = GroupIdentityDownlink {
                            group_identity_attachment: Some(GroupIdentityAttachment {
                                group_identity_attachment_lifetime: 0,
                                class_of_usage: giu.class_of_usage.unwrap_or(0),
                            }),
                            group_identity_detachment_uplink: None,
                            gssi: Some(gssi),
                            address_extension: None,
                            vgssi: None,
                        };
                        accepted_groups.push(gid);
                    }
                    Err(ClientMgrErr::ClientNotFound { .. }) => {
                        // Terminal was removed (T351 second expiry) while PDU was in flight â€” ignore.
                        tracing::debug!("Group attach for ISSI {} gssi={} skipped: client no longer registered", issi, gssi);
                    }
                    Err(e) => {
                        tracing::warn!("Failed attaching MS {} to group {}: {:?}", issi, gssi, e);
                    }
                }
            }
        }

        if !aff_groups.is_empty() {
            self.emit_subscriber_update(queue, issi, aff_groups, BrewSubscriberAction::Affiliate);
        }
        if !deaff_groups.is_empty() {
            self.emit_subscriber_update(queue, issi, deaff_groups, BrewSubscriberAction::Deaffiliate);
        }
        if !reattached_groups.is_empty() {
            // A group the radio attaches again while it is still attached here (its group report
            // after a cell change, TS 100 392-2 clause 16.4.1.1 a)) is no change for the network,
            // so Brew hears nothing. CMCE must hear it: the radio ignored the late-entry D-SETUP
            // sent before its own registration, and CMCE repeats it at once on this report instead
            // of leaving the radio out of a running call until the periodic one.
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Mm,
                dest: TetraEntity::Cmce,
                msg: SapMsgInner::MmSubscriberUpdate(MmSubscriberUpdate {
                    issi,
                    groups: reattached_groups,
                    action: BrewSubscriberAction::Affiliate,
                }),
            });
        }

        // Emit a full snapshot so the dashboard can render both current affiliations and the
        // persistent DGNA catalog for this MS.
        self.emit_group_snapshots(issi);

        accepted_groups
    }

    /// Sends a D-LOCATION UPDATE COMMAND to force the radio to re-register
    /// with full group identity report
    /// Send D-ATTACH-DETACH-GROUP-IDENTITY-ACKNOWLEDGEMENT with reject.
    /// ETSI EN 300 392-2 Â§16.3.4: used when MS is not registered.
    fn send_d_attach_detach_ack_reject(&self, queue: &mut MessageQueue, issi: u32, handle: u32) {
        let pdu = DAttachDetachGroupIdentityAcknowledgement {
            group_identity_accept_reject: 1, // 1 = reject per ETSI Â§14.8.7
            reserved: false,
            proprietary: None,
            group_identity_downlink: None,
            group_identity_security_related_information: None,
        };
        let mut sdu = BitBuffer::new_autoexpand(16);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        tracing::debug!("-> DAttachDetachGroupIdentityAcknowledgement (reject) to ISSI {}", issi);
        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        };
        queue.push_back(msg);
    }

    fn send_d_attach_detach_ack(
        &self,
        queue: &mut MessageQueue,
        issi: u32,
        handle: u32,
        groups: &[u32],
        tx_reporter: Option<TxReporter>,
    ) {
        use tetra_pdus::mm::fields::group_identity_attachment::GroupIdentityAttachment;
        use tetra_pdus::mm::fields::group_identity_downlink::GroupIdentityDownlink;
        let mut gid: Vec<GroupIdentityDownlink> = groups
            .iter()
            .map(|&gssi| GroupIdentityDownlink {
                group_identity_attachment: Some(GroupIdentityAttachment {
                    // 0 = Attachment not needed = persistent on MS side. See the
                    // long comment in try_attach_detach_groups for why this
                    // (rather than 1 / "until next ITSI attach") is the correct
                    // choice for scan-list-heavy Motorola radios.
                    group_identity_attachment_lifetime: 0,
                    class_of_usage: 4,
                }),
                group_identity_detachment_uplink: None,
                gssi: Some(gssi),
                address_extension: None,
                vgssi: None,
            })
            .collect();
        self.address_groups_for(issi, &mut gid, &HashMap::new(), true);
        let ack = DAttachDetachGroupIdentityAcknowledgement {
            group_identity_accept_reject: 0,
            reserved: false,
            proprietary: None,
            group_identity_downlink: if gid.is_empty() { None } else { Some(gid) },
            group_identity_security_related_information: None,
        };
        let mut sdu = BitBuffer::new_autoexpand(32);
        if ack.to_bitbuf(&mut sdu).is_ok() {
            sdu.seek(0);
            tracing::debug!("-> DAttachDetachGroupIdentityAcknowledgement (ack-only) sdu {}", sdu.dump_bin());
            queue.push_back(SapMsg {
                sap: Sap::LmmSap,
                src: TetraEntity::Mm,
                dest: TetraEntity::Mle,
                msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                    sdu,
                    handle,
                    address: TetraAddress::issi(issi),
                    layer2service: Layer2Service::Acknowledged,
                    stealing_permission: false,
                    stealing_repeats_flag: false,
                    encryption_flag: false,
                    encryption_override: self.registration_encryption.get(&issi).copied(),
                    is_null_pdu: false,
                    tx_reporter,
                }),
            });
        }
    }

    /// Class of usage advertised in DGNA group attachments. 4 mirrors the value the normal
    /// affiliation ACK path (`send_d_attach_detach_ack`) already sends, so DGNA-assigned groups
    /// behave identically to ones the radio affiliated itself.
    const DGNA_CLASS_OF_USAGE: u8 = 4;

    /// DGNA (Dynamic Group Number Assignment) â€” BS-initiated group attach/detach for one terminal,
    /// driven from the dashboard. SS-DGNA = TS 100 392-12-22 V1.5.1; legacy fallback = EN 300 392-2
    /// V2.4.1 cl.16.8.
    ///
    /// Local-only: updates the BS-side affiliation (so local group calls and group SDS route to the
    /// terminal) and asks the air-interface to be updated. By default that is an SS-DGNA
    /// ASSIGN/DEASSIGN handed to CMCE for a D-FACILITY; with `dgna_use_ss_facility = false` it falls
    /// back to an unsolicited MM D-ATTACH/DETACH GROUP IDENTITY. Brew is intentionally not involved.
    ///
    /// Returns `true` if the command was accepted and the regroup was put on the air.
    fn do_dgna(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        gssi: u32,
        mnemonic: Option<String>,
        attachment_mode: u8,
        attach: bool,
    ) -> bool {
        let verb = if attach { "assign" } else { "deassign" };
        let is_dynamic = self.config.state_read().subscribers.has_dgna_group(issi, gssi);
        let is_attached = self.config.state_read().subscribers.attached_groups_of(issi).contains(&gssi);
        let route_gssi_hint = (!attach && is_attached).then_some(gssi);

        // A GSSI is a 24-bit TETRA SSI. The SS-DGNA D-FACILITY encodes it into a 24-bit field, so a
        // wider value would overflow the PDU serializer's `write_bits` assertion and panic the whole
        // cell (the entities run on one un-isolated stack thread). This is the single MM funnel for
        // every DGNA request — including unvalidated dashboard input — so reject an out-of-range
        // group identity here, before any state mutation or PDU build. (0 is the "no group"
        // sentinel used across the call/voice paths, so it is rejected too.)
        const MAX_TETRA_SSI: u32 = 0xFF_FFFF;
        if gssi == 0 || gssi > MAX_TETRA_SSI {
            tracing::warn!(
                "DGNA: refusing {} of out-of-range GSSI {} for ISSI {} (must be 1..=16777215)",
                verb,
                gssi,
                issi
            );
            self.emit_dgna_status(
                issi,
                gssi,
                attach,
                false,
                "MM",
                format!("Rejected: GSSI {} out of range (must be 1..=16777215)", gssi),
            );
            return false;
        }

        // The terminal must be registered on the cell â€” we cannot regroup a radio that is not here.
        if !self.client_mgr.client_is_known(issi) {
            tracing::warn!(
                "DGNA: ISSI {} is not registered on this cell â€” ignoring {} of GSSI {}",
                issi,
                verb,
                gssi
            );
            self.emit_dgna_status(
                issi,
                gssi,
                attach,
                false,
                "MM",
                format!("Rejected: ISSI {} is not registered on this cell", issi),
            );
            return false;
        }

        if attach && GroupIdentityAttachmentMode::try_from(attachment_mode as u64).is_err() {
            tracing::warn!(
                "DGNA: refusing assign of GSSI {} to ISSI {} with invalid attachment mode {}",
                gssi,
                issi,
                attachment_mode
            );
            self.emit_dgna_status(
                issi,
                gssi,
                attach,
                false,
                "MM",
                format!("Rejected: invalid attachment mode {}", attachment_mode),
            );
            return false;
        }

        if !attach && !is_dynamic && !is_attached {
            tracing::warn!("DGNA: refusing deassign of unknown GSSI {} from ISSI {}", gssi, issi);
            self.emit_dgna_status(
                issi,
                gssi,
                false,
                false,
                "MM",
                format!("Rejected: GSSI {} is neither attached nor in the DGNA registry", gssi),
            );
            return false;
        }

        // Apply to the MM client registry. client_group_attach also validates the GSSI is a legal
        // group address (range + is_group + may_attach); an invalid GSSI returns an error here.
        match self.client_mgr.client_group_attach(issi, gssi, attach) {
            Ok(_changed) => {
                // Mirror into the shared subscriber state used for local call/SDS routing and notify
                // CMCE. Done unconditionally on success so DGNA stays authoritative even if the BS
                // believed the affiliation already matched (no desync window â€” FH-BUG-022/025).
                // Tell a Brew server with `dgna-report` (control channel), so it knows the groups
                // given by DGNA also when they were given on this station's dashboard.
                if let Some(cep) = &self.control {
                    cep.respond(crate::net_control::dgna_report::changed(issi, gssi, mnemonic.clone(), attachment_mode, attach));
                }
                if attach {
                    let mut state = self.config.state_write();
                    state.subscribers.remember_dgna_group(issi, gssi, mnemonic.clone(), attachment_mode);
                    state.subscribers.affiliate(issi, gssi);
                    self.emit_subscriber_update(queue, issi, vec![gssi], BrewSubscriberAction::Affiliate);
                } else {
                    let mut state = self.config.state_write();
                    state.subscribers.deaffiliate(issi, gssi);
                    if is_dynamic {
                        state.subscribers.forget_dgna_group(issi, gssi);
                    }
                    self.emit_subscriber_update(queue, issi, vec![gssi], BrewSubscriberAction::Deaffiliate);
                }
            }
            Err(e) => {
                tracing::warn!("DGNA: cannot {} GSSI {} on ISSI {}: {:?}", verb, gssi, issi, e);
                self.emit_dgna_status(issi, gssi, attach, false, "MM", format!("Rejected: {:?}", e));
                return false;
            }
        }

        self.emit_dgna_status(
            issi,
            gssi,
            attach,
            true,
            "MM",
            if attach {
                format!("Queued: GSSI {} assigned in MM state", gssi)
            } else if is_dynamic {
                format!("Queued: dynamic GSSI {} deassigned in MM state", gssi)
            } else {
                format!("Queued: static GSSI {} detached in MM state", gssi)
            },
        );

        // Put the regroup on the air. By default this is an SS-DGNA ASSIGN/DEASSIGN carried in a
        // CMCE D-FACILITY (TS 100 392-12-22 V1.5.1; transport EN 300 392-9 V1.7.1) - that SS PDU
        // both *defines* the group and attaches it (cl.6.5.2.1), which is what makes the dynamic
        // talkgroup appear and be selectable on a real terminal. The group attach/detach state and
        // affiliation above are unchanged; CMCE owns only the air-interface emission, so we hand the
        // request off over the Control SAP. The `dgna_use_ss_facility = false` rollback keeps the
        // legacy MM-only D-ATTACH/DETACH GROUP IDENTITY (EN 300 392-2 V2.4.1 cl.16.8), which only
        // toggles the L2 attachment of a group the radio already knows.
        if self.config.config().cell.dgna_use_ss_facility {
            queue.push_back(SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Mm,
                dest: TetraEntity::Cmce,
                msg: SapMsgInner::CmceSsDgnaAssign {
                    issi,
                    gssi,
                    mnemonic,
                    attachment_mode,
                    route_gssi_hint,
                    attach,
                },
            });
        } else {
            self.send_d_attach_detach_group_identity(queue, issi, gssi, attach);
        }

        // Persist for restart recovery (debounced) and refresh the dashboard with the full group set.
        self.recovery_mark_dirty();
        self.emit_group_snapshots(issi);

        tracing::info!(
            "DGNA: {} GSSI {} {} ISSI {}",
            if attach { "assigned" } else { "deassigned" },
            gssi,
            if attach { "to" } else { "from" },
            issi
        );
        true
    }

    /// Build and queue an unsolicited D-ATTACH/DETACH GROUP IDENTITY for a single GSSI, addressed to
    /// `issi`, requesting an acknowledgement. `attach == true` carries a (persistent) group identity
    /// attachment; `false` carries a detachment. Used by [`Self::do_dgna`].
    fn send_d_attach_detach_group_identity(&self, queue: &mut MessageQueue, issi: u32, gssi: u32, attach: bool) {
        let mut gid = GroupIdentityDownlink {
            group_identity_attachment: attach.then_some(GroupIdentityAttachment {
                // 0 = "attachment not needed" â†’ persistent on the MS until an explicit detach.
                // Matches the affiliation-ACK path; see try_attach_detach_groups for why lifetime=0
                // (not 1) is correct for scan-list-heavy Motorola radios (FH-BUG-022).
                group_identity_attachment_lifetime: 0,
                class_of_usage: Self::DGNA_CLASS_OF_USAGE,
            }),
            // 2-bit group identity detachment field; 0 = unknown/default. The attach/detach type
            // identifier plus the GSSI are what make the MS drop the group.
            group_identity_detachment_uplink: (!attach).then_some(0u8),
            gssi: Some(gssi),
            address_extension: None,
            vgssi: None,
        };
        self.address_groups_for(issi, std::slice::from_mut(&mut gid), &HashMap::new(), true);
        let pdu = DAttachDetachGroupIdentity {
            group_identity_report: false,
            group_identity_acknowledgement_request: true,
            // false = amend the existing list (do NOT detach everything else first). DGNA touches one
            // group at a time and must leave the radio's other affiliations intact.
            group_identity_attach_detach_mode: false,
            proprietary: None,
            group_report_response: None,
            group_identity_downlink: Some(vec![gid]),
            group_identity_security_related_information: None,
        };

        let mut sdu = BitBuffer::new_autoexpand(32);
        if pdu.to_bitbuf(&mut sdu).is_err() {
            tracing::error!("DGNA: failed serializing D-ATTACH/DETACH GROUP IDENTITY for ISSI {}", issi);
            return;
        }
        sdu.seek(0);
        tracing::debug!(
            "-> DAttachDetachGroupIdentity (DGNA {}) gssi={} issi={} sdu {}",
            if attach { "attach" } else { "detach" },
            gssi,
            issi,
            sdu.dump_bin()
        );
        self.emit_dgna_status(
            issi,
            gssi,
            attach,
            true,
            "MM",
            format!(
                "Queued legacy MM D-ATTACH/DETACH GROUP IDENTITY ({})",
                if attach { "attach" } else { "detach" }
            ),
        );

        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle: 0, // unsolicited, BS-initiated â€” no inbound L2 handle to echo
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        });
    }

    /// Handle U-ATTACH/DETACH GROUP IDENTITY ACKNOWLEDGEMENT â€” the terminal's reply to a BS-initiated
    /// D-ATTACH/DETACH GROUP IDENTITY (DGNA). BS-side group state is committed optimistically when the
    /// DGNA is issued, so this is confirmation/telemetry only: log the outcome.
    fn rx_u_attach_detach_group_identity_ack(&mut self, _queue: &mut MessageQueue, mut message: SapMsg) {
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let issi = prim.received_address.ssi;
        match UAttachDetachGroupIdentityAcknowledgement::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::info!("DGNA: ISSI {} acknowledged group identity change: {:?}", issi, pdu);
                if let Some(groups) = &pdu.group_identity_uplink {
                    for group in groups {
                        if let Some(gssi) = group.gssi {
                            let attach = group.class_of_usage.is_some();
                            self.emit_dgna_status(
                                issi,
                                gssi,
                                attach,
                                true,
                                "MM",
                                format!("Legacy MM ACK received ({})", if attach { "attach" } else { "detach" }),
                            );
                        }
                    }
                } else {
                    self.emit_dgna_status(issi, 0, true, true, "MM", "Legacy MM ACK received".to_string());
                }
            }
            Err(e) => {
                tracing::warn!(
                    "DGNA: failed parsing U-ATTACH/DETACH GROUP IDENTITY ACK from {}: {:?} {}",
                    issi,
                    e,
                    prim.sdu.dump_bin()
                );
                self.emit_dgna_status(issi, 0, true, false, "MM", format!("Legacy MM ACK parse failed: {:?}", e));
            }
        }
    }

    fn mark_group_report_pending(&mut self, issi: u32) {
        self.group_report_in_flight.insert(issi, Instant::now());
        if let Some(pending) = self.pending_ciphering.get_mut(&issi)
            && pending.ciphering.is_none()
        {
            pending.awaiting_group_report = true;
            pending.started = Instant::now();
        }
    }

    /// Attach the final group-report LLC receipt to the pending ciphering transition.
    fn prepare_group_report_completion(&mut self, issi: u32) -> Option<TxReporter> {
        self.group_report_in_flight.remove(&issi);
        let pending = self.pending_ciphering.get_mut(&issi)?;
        if !pending.awaiting_group_report {
            return None;
        }
        let reporter = TxReporter::new();
        pending.reporter = reporter.clone();
        pending.awaiting_group_report = false;
        pending.started = Instant::now();
        tracing::info!(
            "MM: ISSI {} group report complete; ciphering waits for final U-ATTACH LLC ACK",
            issi
        );
        Some(reporter)
    }

    fn send_d_location_update_command(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32) {
        self.mark_group_report_pending(issi);
        // In an SC2 cell the D-LOCATION-UPDATE-COMMAND must carry Cipher control=1
        // and the cell's KSG/SCKN. Sending None here used to signal Cipher control=0
        // on reactive recovery / DMO->TMO re-attach, potentially downgrading an MS
        // that had just transmitted encrypted MAC-ACCESS. EN 300 392-7 6.6.2.1.2.
        // The COMMAND itself remains clear: the MS may not have a live L2 AIE context.
        let ciphering = {
            let cfg = self.config.config();
            crate::aie::effective(&cfg).map(crate::aie::preferred_parameters)
        };
        tracing::info!(
            "MM: D-LOCATION-UPDATE-COMMAND to ISSI {}: group_report=true ciphering={:?}",
            issi, ciphering
        );
        Self::send_d_location_update_command_options(queue, issi, handle, true, ciphering, None);
    }

    fn send_d_location_update_command_options(
        queue: &mut MessageQueue,
        issi: u32,
        handle: u32,
        group_identity_report: bool,
        ciphering: Option<tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters>,
        tx_reporter: Option<tetra_core::tx_receipt::TxReporter>,
    ) {
        let pdu = DLocationUpdateCommand {
            group_identity_report,
            cipher_control: ciphering.is_some(),
            ciphering_parameters: ciphering.map(|parameters| parameters.to_bits()),
            address_extension: None,
            cell_type_control: None,
            proprietary: None,
        };

        let mut sdu = BitBuffer::new_autoexpand(16);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        tracing::debug!("-> DLocationUpdateCommand sdu {}", sdu.dump_bin());

        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter,
            }),
        };
        queue.push_back(msg);
    }

    /// Which case of clause 16.4.1.1 a migrating location update is. Migration needs Multi
    /// Network on and the cell broadcasting "migration supported" (`[cell_info] migration`,
    /// clause 18.5.2.1); the request has to carry the MNI of the MS (cases b) and c)).
    /// Whether a location update names an ITSI of another network (address extension, clause
    /// 16.10.1). Only with Multi Network on; off keeps the old handling.
    fn names_other_network(&self, address_extension: Option<u64>) -> bool {
        let cfg = self.config.config();
        if !cfg.multi_network.enabled {
            return false;
        }
        address_extension.is_some_and(|ext| {
            let mni = Mni::from_address_extension(ext);
            mni.mcc != cfg.net.mcc || mni.mnc != cfg.net.mnc
        })
    }

    fn migration_case(&self, address_extension: Option<u64>) -> Migration {
        let cfg = self.config.config();
        let mn = &cfg.multi_network;
        if !mn.enabled || !cfg.migration_supported() {
            return Migration::Refused;
        }
        let Some(ext) = address_extension else {
            return Migration::Refused;
        };
        let mni = Mni::from_address_extension(ext);
        if mni.mcc == cfg.net.mcc && mni.mnc == cfg.net.mnc {
            return Migration::Home;
        }
        // With a Brew server that offers `mni` the network has to be the server's own (a cell of
        // another network reached `via` it, whose radios come from the server's network) or one
        // it reaches and that is up (its `SERVICE_NETWORKS`), and, when `networks` is set, also
        // in that list. Without such a server only `networks` counts and visitors stay inside
        // this station.
        let server_ok = match &self.config.state_read().multi_network.server {
            Some((this, list)) => *this == mni || list.iter().any(|n| n.mni == mni && n.up),
            None => !mn.networks.is_empty(),
        };
        let listed = mn.networks.is_empty() || mn.networks.contains(&mni);
        if server_ok && listed {
            Migration::Visitor(mni)
        } else {
            tracing::info!("MM: migration from network {} refused: not a network this station accepts now", mni);
            Migration::Refused
        }
    }

    /// First step of case b) (clause 16.4.1.1): allocate a (V)ASSI and send it in a D-LOCATION
    /// UPDATE PROCEEDING with the MNI of the MS, on the USSI the request came on (clause
    /// 23.4.1.2.5). Nothing else changes: the radio registers with its second U-LOCATION UPDATE
    /// DEMAND on the (V)ASSI. No (V)ASSI left: D-LOCATION UPDATE REJECT with the MNI.
    fn start_identity_exchange(
        &mut self,
        queue: &mut MessageQueue,
        address: TetraAddress,
        handle: u32,
        pdu: &ULocationUpdateDemand,
        mni: Mni,
    ) {
        // "The USSI shall be equal to the ISSI used by the MS in its home network" (23.4.1.2.5);
        // the optional SSI element holds the same ISSI.
        let home_issi = pdu.ssi.map(|s| s as u32).unwrap_or(address.ssi);
        let cfg = self.config.config();
        let client_mgr = &self.client_mgr;
        let allocated = self.visitors.allocate(&cfg.multi_network, mni, home_issi, Instant::now(), |v| {
            client_mgr.client_is_known(v)
        });
        let Some((vassi, previous)) = allocated else {
            tracing::warn!("MM: no free (V)ASSI for visitor {}:{} — rejecting with Congestion", mni, home_issi);
            Self::send_d_location_update_reject_to(
                queue,
                address,
                handle,
                pdu.location_update_type,
                Some(mni.address_extension() as u64),
                RejectCause::Congestion,
                None,
            );
            return;
        };
        // The old (V)ASSI became invalid (clause 16.4.7.1): forget the registration on it.
        if let Some(old) = previous {
            self.config.state_write().multi_network.visitors.remove(&old);
            if let Some(client) = self.client_mgr.remove_client(old) {
                // A registration the presence check already dropped was deregistered then.
                let registered = self.config.state_read().subscribers.is_registered(old);
                self.deregister_subscriber(old);
                if registered {
                    if !client.groups.is_empty() {
                        let groups: Vec<u32> = client.groups.iter().copied().collect();
                        self.emit_subscriber_update(queue, old, groups, BrewSubscriberAction::Deaffiliate);
                    }
                    self.emit_subscriber_update(queue, old, Vec::new(), BrewSubscriberAction::Deregister);
                }
                self.recovery_mark_dirty();
            }
        }
        tracing::info!(
            "MM: visitor {}:{} migrating ({:?}) — (V)ASSI {} in D-LOCATION UPDATE PROCEEDING",
            mni,
            home_issi,
            pdu.location_update_type,
            vassi
        );
        let response = DLocationUpdateProceeding {
            ssi: vassi,
            address_extension: mni.address_extension(),
            proprietary: None,
        };
        let mut sdu = BitBuffer::new_autoexpand(56);
        response.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        tracing::debug!("-> {:?} sdu {}", response, sdu.dump_bin());
        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address,
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        });
    }

    fn send_d_location_update_reject_cause(
        queue: &mut MessageQueue,
        issi: u32,
        handle: u32,
        location_update_type: LocationUpdateType,
        address_extension: Option<u64>,
        reject_cause: RejectCause,
    ) {
        Self::send_d_location_update_reject_ciphering(queue, issi, handle, location_update_type, address_extension, reject_cause, None);
    }

    /// D-LOCATION UPDATE REJECT that, for a ciphering refusal, carries the cell's preferred
    /// ciphering parameters (EN 300 392-7 clause 6.6.2.1.2).
    fn send_d_location_update_reject_ciphering(
        queue: &mut MessageQueue,
        issi: u32,
        handle: u32,
        location_update_type: LocationUpdateType,
        address_extension: Option<u64>,
        reject_cause: RejectCause,
        preferred: Option<tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters>,
    ) {
        Self::send_d_location_update_reject_to(
            queue,
            TetraAddress::issi(issi),
            handle,
            location_update_type,
            address_extension,
            reject_cause,
            preferred,
        );
    }

    /// D-LOCATION UPDATE REJECT on a given layer 2 address (the USSI for a migrating radio,
    /// clause 16.4.1.1 b)).
    fn send_d_location_update_reject_to(
        queue: &mut MessageQueue,
        address: TetraAddress,
        handle: u32,
        location_update_type: LocationUpdateType,
        address_extension: Option<u64>,
        reject_cause: RejectCause,
        preferred: Option<tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters>,
    ) {
        let pdu = DLocationUpdateReject {
            location_update_type,
            reject_cause: reject_cause as u8,
            cipher_control: preferred.is_some(),
            ciphering_parameters: preferred.map(|p| p.to_bits()),
            address_extension,
            cell_type_control: None,
            proprietary: None,
        };

        let mut sdu = BitBuffer::new_autoexpand(16);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        tracing::debug!("-> {} sdu {}", pdu, sdu.dump_bin());

        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address,
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        };
        queue.push_back(msg);
    }

    /// Sends a D-MM-STATUS with ChangeOfEnergySavingModeResponse
    fn send_d_mm_status_energy_saving(queue: &mut MessageQueue, issi: u32, handle: u32, esi: EnergySavingInformation) {
        let pdu = DMmStatus {
            status_downlink: StatusDownlink::ChangeOfEnergySavingModeResponse,
            energy_saving_information: Some(esi),
        };

        let mut sdu = BitBuffer::new_autoexpand(32);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        tracing::debug!("-> {} sdu {}", pdu, sdu.dump_bin());

        let msg = SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: None,
                is_null_pdu: false,
                tx_reporter: None,
            }),
        };
        queue.push_back(msg);
    }

    fn feature_check_u_itsi_detach(pdu: &UItsiDetach) -> bool {
        let supported = true;
        if pdu.address_extension.is_some() {
            unimplemented_log!("Unsupported address_extension present");
        };
        if pdu.proprietary.is_some() {
            unimplemented_log!("Unsupported proprietary present");
        };
        supported
    }

    fn rx_u_tei_provide(&mut self, _queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_u_tei_provide");
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        let pdu = match UTeiProvide::from_bitbuf(&mut prim.sdu) {
            Ok(pdu) => {
                tracing::debug!("<- {:?}", pdu);
                pdu
            }
            Err(e) => {
                tracing::warn!("Failed parsing UTeiProvide: {:?} {}", e, prim.sdu.dump_bin());
                return;
            }
        };

        let issi = prim.received_address.ssi;
        tracing::info!("MM: TEI received from ISSI {} â†’ TEI={} ({:060b})", issi, pdu.tei_hex(), pdu.tei,);

        // Store TEI in client state for future use (e.g. whitelist checking)
        if let Err(e) = self.client_mgr.set_client_tei(issi, pdu.tei) {
            tracing::warn!("MM: failed to store TEI for ISSI {}: {:?}", issi, e);
        }
    }

    fn feature_check_u_location_update_demand(pdu: &ULocationUpdateDemand) -> bool {
        let mut supported = true;
        // Migrating requests only get here as case c) of clause 16.4.1.1 (a radio of this network
        // coming back): refused ones and case b) are answered before this check.
        if pdu.location_update_type == LocationUpdateType::DisabledMsUpdating {
            unimplemented_log!("Unsupported {}", pdu.location_update_type);
            supported = false;
        }
        if pdu.request_to_append_la == true {
            unimplemented_log!("Unsupported request_to_append_la == true");
            supported = false;
        }
        if pdu.la_information.is_some() {
            unimplemented_log!("Unsupported la_information present");
        }
        if pdu.ssi.is_some() {
            tracing::debug!("DemandLocationUpdating: ssi present (expected from radio, ignored)");
        }
        if pdu.address_extension.is_some() {
            tracing::debug!("DemandLocationUpdating: address_extension present (expected from radio, ignored)");
        }
        if pdu.group_report_response.is_some() {
            tracing::debug!("DemandLocationUpdating: group_report_response present (expected from radio, ignored)");
        }
        if pdu.extended_capabilities.is_some() {
            unimplemented_log!("Unsupported extended_capabilities present");
        }
        if pdu.proprietary.is_some() {
            unimplemented_log!("Unsupported proprietary present");
        }

        supported
    }

    /// Check for unsupported features in U-ATTACH/DETACH GROUP IDENTITY
    /// Returns false if a critical feature is missing
    fn feature_check_u_attach_detach_group_identity(pdu: &UAttachDetachGroupIdentity) -> bool {
        let mut supported = true;
        if pdu.group_identity_report == true {
            unimplemented_log!("Unsupported group_identity_report == true");
        }
        if pdu.group_identity_uplink.is_none() {
            unimplemented_log!("Missing group_identity_uplink");
            supported = false;
        }
        if pdu.group_report_response.is_some() {
            tracing::debug!("UAttachDetachGroupIdentity: group_report_response present (expected from radio, ignored)");
        }
        if pdu.proprietary.is_some() {
            unimplemented_log!("Unsupported proprietary present");
        }

        supported
    }
}

/// Explicit detach is immediate; an RF disappearance has no message, so challenge idle radios
/// and retain their registration throughout the full response grace period.
impl MmBs {
    fn registration_probe_call_busy(&mut self, issi: u32) -> bool {
        let groups = self
            .client_mgr
            .get_client_by_issi(issi)
            .map(|client| client.groups.clone())
            .unwrap_or_default();
        let state = self.config.state_read();
        state.registration_probe_busy_issis.contains(&issi)
            || state.active_call_ts.contains_key(&issi)
            || groups.iter().any(|group| state.active_call_ts.contains_key(group))
    }

    fn send_registration_check(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        presence_enabled: bool,
    ) -> Option<tetra_core::tx_receipt::TxReporter> {
        if presence_enabled {
            let ciphering = self.client_mgr.get_client_by_issi(issi).and_then(|client| client.ciphering);
            // A presence check must not detach all groups or change the agreed security class.
            let receipt = tetra_core::tx_receipt::TxReporter::new();
            Self::send_d_location_update_command_options(queue, issi, 0, false, ciphering, Some(receipt.clone()));
            Some(receipt)
        } else {
            self.send_d_location_update_command(queue, issi, 0);
            None
        }
    }

    /// A live configuration reload moved this cell to another location area. The radios
    /// registered here hold the old LA in their registered area and a radio that stays on the
    /// cell has no reselection that would make it register (TS 100 392-2 clause 16.4.1.0), so the
    /// SwMI asks each of them to register again with D-LOCATION UPDATE COMMAND (clause 16.4.3),
    /// one radio per TDMA frame like the presence checks.
    fn follow_location_area(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        let generation = self.config.config_generation();
        if generation != self.la_generation {
            self.la_generation = generation;
            let identity = self.config.live_identity();
            if identity != self.cell_identity {
                self.cell_identity = identity;
                self.la_current = self.config.config().cell.location_area;
                match identity {
                    // A new identity takes the LA along: everything registered is gone.
                    Some(identity) => self.reset_registrations(queue, Some(identity)),
                    None => match self.config.retirement() {
                        Some(tetra_config::bluestation::Retirement::DropRegistrations) => self.reset_registrations(queue, None),
                        _ => {
                            // Another cell serves the location area: the radios reselect to it
                            // without registering (TS 100 392-2 clause 16.4.1.0) and the site
                            // switch moves their registrations there.
                            tracing::info!("MM: cell retired by a live reload; its radios stay registered in the location area");
                            self.la_change_pending.clear();
                        }
                    },
                }
                return;
            }
            let la = self.config.config().cell.location_area;
            if la != self.la_current {
                let issis = self.client_mgr.all_known_issis();
                tracing::info!(
                    "MM: location area {} -> {} by a live reload: asking {} registered radio(s) to register again (D-LOCATION-UPDATE-COMMAND)",
                    self.la_current,
                    la,
                    issis.len()
                );
                self.la_current = la;
                self.la_change_pending = issis.into_iter().collect();
            }
        }
        if self.la_change_pending.is_empty() {
            return;
        }
        let frame = ts.to_int() / 4;
        if self.la_change_last_frame == Some(frame) {
            return;
        }
        while let Some(issi) = self.la_change_pending.pop_front() {
            // A radio that left in the meantime is not asked.
            if self.client_mgr.get_client_by_issi(issi).is_none() {
                continue;
            }
            self.la_change_last_frame = Some(frame);
            self.send_d_location_update_command(queue, issi, 0);
            break;
        }
    }

    /// A security class or cipher key change saved at run time (`config_reload::reload_with`
    /// holds it in `StackState::air_change`). First it is announced to every registered radio with
    /// D-CK CHANGE DEMAND for the first slot of the multiframe at or after the configured lead
    /// time (EN 300 392-7 clauses 4.5.5.0, 4.5.5.6, 4.5.6.1 to 4.5.6.3); UMAC switches the cipher
    /// and SYSINFO on that slot. A few slots later the change is committed to the cell's config.
    /// Radios registered in clear are told too: on a change from class 1 they must register again
    /// (clause 4.5.6.0); on a change to class 1 encrypted radios stay registered in clear.
    fn follow_air_change(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        let Some(change) = self.config.state_read().air_change.clone() else {
            return;
        };
        let cfg = self.config.config();
        let from = crate::aie::on_air(cfg.security.aie.as_ref());
        let to = crate::aie::on_air(change.target.as_ref());
        let Some(at) = change.at else {
            if tetra_config::bluestation::debug_with_secrets(&from) == tetra_config::bluestation::debug_with_secrets(&to) {
                // Nothing on air changes (a staged key, clear groups): commit at once.
                self.commit_air_change(change.target, from.map(|f| f.0), to.map(|t| t.0));
                return;
            }
            let now = now_ms();
            let at = sck_change_slot(ts, now + change.lead_secs * 1000, now);
            let from_class = from.as_ref().map_or(1, |f| f.0);
            let (change_of_class, key) = match &to {
                None => (0b01, KeyChange::NoCipherKey),
                Some((class, sckn, vn, _)) => {
                    let key = if *class == 3 { KeyChange::Cck(*vn) } else { KeyChange::Sck(vec![(sckn & 0x1f, *vn)]) };
                    (if *class == from_class { 0b00 } else { *class }, key)
                }
            };
            let pdu = DCkChangeDemand { ack_required: false, change_of_class, key, time: ChangeTime::AbsoluteIv { t: at.t, f: at.f, m: at.m, h: at.h } };
            let mut radios = self.client_mgr.all_known_issis();
            radios.sort_unstable();
            tracing::warn!(
                "MM: security change by a live reload: class {} -> {} ({}) from {}/{}/{}/{}, announced to {} registered radio(s) with D-CK CHANGE DEMAND",
                from_class,
                to.as_ref().map_or(1, |t| t.0),
                match &to {
                    None => "no cipher key".to_string(),
                    Some((3, _, vn, _)) => format!("CCK-id {vn}"),
                    Some((_, n, vn, _)) => format!("SCKN {n} version {vn}"),
                },
                at.h,
                at.m,
                at.f,
                at.t,
                radios.len()
            );
            for issi in radios {
                self.send_auth_pdu(queue, issi, 0, "DCkChangeDemand", |b| pdu.to_bitbuf(b));
            }
            if let Some(c) = self.config.state_write().air_change.as_mut() {
                c.at = Some(at);
            }
            return;
        };
        if ts.diff(at) >= AIR_CHANGE_COMMIT_SLOTS {
            self.commit_air_change(change.target, from.map(|f| f.0), to.map(|t| t.0));
        }
    }

    fn commit_air_change(&mut self, target: Option<tetra_config::bluestation::CfgAie>, from: Option<u8>, to: Option<u8>) {
        let mut cfg = (*self.config.config()).clone();
        cfg.security.aie = target;
        {
            let mut state = self.config.state_write();
            state.air_change = None;
            // The dashboard can revoke Fleet Control without reloading the config.
            // Committing the radio change must not reinstate the old permission.
            if let Some(channel) = &mut cfg.control {
                channel.fleet_control = state.fleet_control.enabled;
            }
        }
        if let Err(e) = self.config.replace_config(cfg) {
            tracing::error!("MM: security change could not be committed: {e}");
            return;
        }
        if from.is_some() && to.is_none() {
            // Class 1 now: encrypted radios stay registered with ciphering off (clause 4.5.6.0).
            let issis: Vec<u32> = self.registration_encryption.keys().copied().collect();
            let mut st = self.config.state_write();
            for issi in issis {
                self.registration_encryption.insert(issi, false);
                st.subscribers.set_encrypted(issi, false);
            }
        }
        tracing::info!("MM: security change in effect: class {}", to.unwrap_or(1));
    }

    /// A live reload gave the cell another colour code, network code or carrier. Every radio on it
    /// loses the cell (the scrambling or the frequency changes) and, finding it again, sees another network and must
    /// register anew (TS 100 392-2 clause 16.4.1.0). The cell is rebuilt in place: each radio is
    /// deregistered towards the network first (groups, then the registration, as for a radio that
    /// left), and the registry, authentication and key state of the old identity are dropped.
    /// `identity` is `None` when the cell is retired: no cell serves its location area any more,
    /// so its radios register anew wherever they reselect to.
    fn reset_registrations(&mut self, queue: &mut MessageQueue, identity: Option<tetra_config::bluestation::CellIdentity>) {
        let issis = self.client_mgr.all_known_issis();
        match identity {
            Some(identity) => tracing::warn!(
                "MM: cell identity changed by a live reload (colour code {}, MCC {}, MNC {}, carrier {}): {} radio(s) deregistered, they register again on the new identity",
                identity.0,
                identity.1,
                identity.2,
                identity.3,
                issis.len()
            ),
            None => tracing::warn!("MM: cell retired by a live reload: {} radio(s) deregistered, they register again on another cell", issis.len()),
        }
        for issi in issis {
            let groups = self
                .client_mgr
                .get_client_by_issi(issi)
                .map(|client| client.groups.iter().copied().collect::<Vec<_>>())
                .unwrap_or_default();
            if !groups.is_empty() {
                self.emit_subscriber_update(queue, issi, groups, BrewSubscriberAction::Deaffiliate);
            }
            self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
            self.deregister_subscriber(issi);
            self.client_mgr.remove_client(issi);
        }
        self.la_change_pending.clear();
        self.registration_probe_receipts.clear();
        self.auth_pending.clear();
        self.auth_passed.clear();
        self.registration_authenticated.clear();
        self.r1_for_accept.clear();
        self.dck.clear();
        self.recovery_mark_dirty();
    }

    fn drive_registration_checks(&mut self, queue: &mut MessageQueue, ts: TdmaTime, now: Instant, rf_ready: bool) {
        let interval_secs = self.config.config().cell.periodic_registration_secs;
        let presence_secs = self.config.config().cell.presence_check_secs;
        let response_grace_secs = if presence_secs == 0 {
            60
        } else {
            self.config.config().cell.presence_response_secs
        };
        let local_stall = self
            .registration_check_last_tick
            .is_some_and(|previous| now.saturating_duration_since(previous) >= Duration::from_secs(5));
        self.registration_check_last_tick = Some(now);
        if !rf_ready {
            self.registration_checks_rf_ready = false;
            return;
        }
        if !self.registration_checks_rf_ready || local_stall {
            // Local RF downtime is not proof that any remote radio has gone away.
            self.client_mgr.resume_registration_checks();
            self.registration_checks_rf_ready = true;
            self.registration_command_last_frame = None;
            self.registration_probe_receipts.clear();
        }
        for issi in self.registration_probe_receipts.keys().copied().collect::<Vec<_>>() {
            let receipt = &self.registration_probe_receipts[&issi];
            if !self.client_mgr.is_pending_command(issi) {
                self.registration_probe_receipts.remove(&issi);
            } else if self.client_mgr.heard_since_registration_command(issi) || receipt.is_acknowledged() {
                // An ACK or a decoded uplink proves presence.
                self.client_mgr.reset_registration_timer_at(issi, now);
                self.registration_probe_receipts.remove(&issi);
            } else if receipt.has_been_transmitted() {
                self.client_mgr.arm_registration_response_grace(issi, response_grace_secs, now);
            } else if self.client_mgr.get_client_by_issi(issi).is_some_and(|client| {
                client.grace_expires_at.is_none()
                    && client.command_sent_at.is_some_and(|queued| now.saturating_duration_since(queued) >= Duration::from_secs(15))
            }) {
                // LLC can retry a locally discarded message. Once that retry/queue window is
                // stale, start a fresh observation window instead of leaving the probe pending
                // forever. No over-air transmission means no evidence that the radio is absent.
                self.client_mgr.reset_registration_timer_at(issi, now);
                self.registration_probe_receipts.remove(&issi);
                tracing::debug!("MM: ISSI {} registration check was not transmitted; deferring without marking unavailable", issi);
            }
        }
        let mut expired = self.client_mgr.collect_registration_checks(interval_secs, presence_secs, now);
        expired.sort_unstable();
        for issi in expired {
            if self.recovery_attempts.contains_key(&issi) || self.auth_pending.contains_key(&issi) || self.auth_result_pending.contains_key(&issi) || self.auth_ack_pending.contains_key(&issi) || self.otar_pending.contains_key(&issi)
            {
                continue;
            }
            // Group listeners are not necessarily listening to MCCH, even if they never PTT.
            // Include individual setup/ringing, not only established traffic channels.
            if self.registration_probe_call_busy(issi) {
                self.client_mgr.reset_registration_timer_at(issi, now);
                continue;
            }
            // A radio already marked unavailable. Within its registered area a radio that was
            // out of coverage for a moment returns without registering (TS 100 392-2 clause
            // 18.3.4.7.1a), so it is still asked (the SwMI may command a registration at any
            // time, clause 16.4.3) for `UNAVAILABLE_RETRY_WINDOW`. After that it is left alone:
            // a radio that is switched off would be commanded every check for ever. It then
            // comes back by registering on its own or, when it is heard on the uplink, through
            // the coverage-return prompt (`maybe_reactive_recovery`), whose pending command is
            // still handled below.
            let registered = self.config.state_read().subscribers.is_registered(issi);
            if registered {
                self.presence_dropped_at.remove(&issi);
            }
            let retry = !registered
                && self
                    .presence_dropped_at
                    .get(&issi)
                    .is_some_and(|at| now.saturating_duration_since(*at) < UNAVAILABLE_RETRY_WINDOW);
            if !registered && !retry && !self.client_mgr.is_pending_command(issi) {
                self.presence_dropped_at.remove(&issi);
                self.client_mgr.reset_registration_timer_at(issi, now);
                continue;
            }
            if self.client_mgr.is_pending_command(issi) {
                let heard = if presence_secs != 0 {
                    self.client_mgr.heard_since_registration_command(issi)
                } else {
                    self.client_mgr.heard_on_air_within(issi, Duration::from_secs(interval_secs as u64))
                };
                if heard {
                    self.client_mgr.reset_registration_timer_at(issi, now);
                    continue;
                }
                // No valid uplink or location update after the challenge. Preserve the client's
                // affiliations for coverage return, but stop advertising it as reachable.
                if self.config.state_read().subscribers.is_registered(issi) {
                    let groups = self
                        .client_mgr
                        .get_client_by_issi(issi)
                        .map(|client| client.groups.iter().copied().collect::<Vec<_>>())
                        .unwrap_or_default();
                    if !groups.is_empty() {
                        self.emit_subscriber_update(queue, issi, groups, BrewSubscriberAction::Deaffiliate);
                    }
                    self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
                    self.deregister_subscriber(issi);
                    if let Some(sink) = &self.telemetry {
                        sink.send(crate::net_telemetry::TelemetryEvent::MsTimeoutDrop { issi });
                    }
                    tracing::info!(
                        "MM: ISSI {} did not answer the registration presence check; marking unavailable",
                        issi
                    );
                    self.presence_dropped_at.retain(|known, _| self.client_mgr.client_is_known(*known));
                    self.presence_dropped_at.insert(issi, now);
                }
                self.client_mgr.reset_registration_timer_at(issi, now);
                self.recovery_mark_dirty();
                continue;
            }
            // Respect energy-economy monitoring windows. Bound a stale window to a six-second
            // scheduling wait, and start the response grace only after MAC confirms transmission.
            const EE_WINDOW_WAIT_SECS: u64 = 6;
            let frame = ts.to_int() / 4;
            if self.registration_command_last_frame == Some(frame) {
                continue;
            }
            if self
                .client_mgr
                .should_send_registration_command_now(issi, ts, interval_secs, presence_secs, EE_WINDOW_WAIT_SECS, now)
            {
                if net_brew::is_site_linked(&self.config) {
                    // Multi-cell: within its location area the radio may have changed cell
                    // without registering (TS 100 392-2 clause 18.3.4.7.1a); the site switch
                    // has the area's other cells ask too.
                    queue.push_back(SapMsg {
                        sap: Sap::Control,
                        src: TetraEntity::Mm,
                        dest: TetraEntity::Brew,
                        msg: SapMsgInner::CmceCallControl(CallControl::SitePresenceProbe { issi }),
                    });
                }
                if let Some(receipt) = self.send_registration_check(queue, issi, presence_secs != 0) {
                    if retry {
                        // No answer is the normal case here, not worth a warning.
                        receipt.expect_loss();
                    }
                    self.client_mgr.queue_registration_command(issi, now);
                    self.registration_probe_receipts.insert(issi, receipt);
                } else {
                    self.client_mgr.set_pending_command(issi, response_grace_secs);
                }
                self.registration_command_last_frame = Some(frame);
            }
        }
    }
}

impl TetraEntityTrait for MmBs {
    fn entity(&self) -> TetraEntity {
        TetraEntity::Mm
    }

    fn set_config(&mut self, config: SharedConfig) {
        // Re-apply the [security] registry bounds so a config swap can't leave the caps behind.
        let sec = config.config();
        self.client_mgr
            .set_limits(sec.security.max_registered_clients, sec.security.registration_rate_limit_per_min);
        self.radio_snapshots_enabled = sec.telemetry.as_ref().is_some_and(|t| t.radio_state_snapshot);
        self.radio_snapshot_config_generation = config.config_generation();
        self.radio_snapshot_dirty = true;
        self.config = config;
    }

    fn tick_start(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        self.expire_authentication();
        self.expire_otar();
        self.process_authentication_acks(queue);
        self.process_pending_ciphering();
        // Drain control commands addressed to the MM entity. We collect into a Vec first so the
        // immutable borrow on `self.control` is released before the handlers run â€” DGNA needs
        // `&mut self` (client registry, subscriber state, telemetry).
        if self.control.is_some() {
            let mut cmds = Vec::new();
            if let Some(cep) = &self.control {
                while let Some(cmd) = cep.try_recv() {
                    cmds.push(cmd);
                }
            }
            for cmd in cmds {
                match cmd {
                    ControlCommand::Dgna {
                        issi,
                        gssi,
                        mnemonic,
                        attachment_mode,
                        attach,
                    } => {
                        self.do_dgna(queue, issi, gssi, mnemonic, attachment_mode, attach);
                    }
                    ControlCommand::OtarCck { issi } => {
                        self.otar_cck_provide(queue, issi);
                    }
                    ControlCommand::OtarSck { issi } => {
                        self.otar_sck_provide(queue, issi, "dashboard");
                    }
                    _ => {
                        tracing::warn!("MM: ignoring unsupported control command {:?}", cmd);
                    }
                }
            }
        }

        let rf_ready = crate::rf_status::get_all()
            .into_iter()
            .any(|(cell, status)| cell == self.config.config().cell_id && status.state == crate::rf_status::RfState::Online);
        self.follow_location_area(queue, ts);
        self.follow_air_change(queue, ts);
        self.drive_registration_checks(queue, ts, Instant::now(), rf_ready);
        self.drive_reactive_recovery(queue);

        // Restart recovery: replay D-LOCATION-UPDATE-COMMANDs to cached terminals awaiting
        // re-registration (no-op once the sweep drains / when recovery is disabled), then flush
        // the cache if dirty + debounce elapsed.
        self.drive_recovery_replay(queue, ts);
        self.recovery_maybe_flush();

        // Republish the per-MS energy-economy monitoring windows into shared state every tick, from
        // the authoritative client registry, so the downlink scheduler (CMCE/SDS) can gate
        // unsolicited traffic to a sleeping MS's wake window without reading stale data. Rebuilt
        // wholesale (like CMCE's active_call_ts) â€” empty when no MS is in energy economy.
        self.publish_monitoring_windows();
        self.publish_radio_state_snapshot(Instant::now());
    }

    fn rx_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::debug!("rx_prim: {:?}", message);
        // tracing::debug!(ts=%message.dltime, "rx_prim: {:?}", message);

        match message.sap {
            Sap::LmmSap => match message.msg {
                SapMsgInner::LmmMleUnitdataInd(_) => {
                    self.rx_lmm_mle_unitdata_ind(queue, message);
                }
                _ => {
                    tracing::error!("BUG: unexpected message or state -- routing error");
                    return;
                }
            },
            Sap::Control => {
                match message.msg {
                    SapMsgInner::MmRequestLocationUpdate { issi } => {
                        self.rx_request_location_update(queue, issi);
                    }
                    SapMsgInner::MsRssiUpdate { issi, rssi_dbfs } => {
                        self.client_mgr.update_client_rssi(issi, rssi_dbfs);
                        // This RSSI sample proves `issi` is RF-present on the uplink right now. If
                        // MM has no record of it (registry lost to a restart while the radio stayed
                        // camped), command it to re-register immediately rather than waiting for its
                        // periodic T351 or a manual DMO/TMO toggle. Not on this burst itself: it
                        // may be the start of the radio's own registration.
                        self.note_unregistered_uplink(issi);
                        // Emit RSSI telemetry for dashboard
                        if let Some(sink) = &self.telemetry {
                            sink.send(crate::net_telemetry::TelemetryEvent::MsRssi { issi, rssi_dbfs });
                        }
                        // Forward to Brew entity for optional export to Brew server.
                        // BrewEntity applies its own rate limiting and checks feature_rssi_export.
                        queue.push_back(SapMsg {
                            sap: Sap::Control,
                            src: TetraEntity::Mm,
                            dest: TetraEntity::Brew,
                            msg: SapMsgInner::MsRssiUpdate { issi, rssi_dbfs },
                        });
                    }
                    SapMsgInner::MmSubscriberUpdate(update)
                        if message.src == TetraEntity::Brew && update.action == BrewSubscriberAction::Deregister =>
                    {
                        // Multi-cell site switch: the MS registered on a sibling cell. Drop it here
                        // silently — it no longer listens to this cell, so nothing goes on air.
                        let issi = update.issi;
                        tracing::info!("MM: ISSI {} moved to another cell — dropping local registration", issi);
                        let groups: Vec<u32> = self
                            .client_mgr
                            .get_client_by_issi(issi)
                            .map(|c| c.groups.iter().copied().collect())
                            .unwrap_or_default();
                        if !groups.is_empty() {
                            self.emit_subscriber_update(queue, issi, groups, BrewSubscriberAction::Deaffiliate);
                        }
                        self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
                        self.client_mgr.remove_client_quiet(issi);
                        self.deregister_subscriber(issi);
                        if let Some(receipt) = self.registration_probe_receipts.get(&issi) {
                            // A presence check still on air goes unanswered now: the radio
                            // has left, which is not worth a warning.
                            receipt.expect_loss();
                        }
                        self.clear_registration_transients(issi);
                        // A visitor that registered elsewhere migrated away: its (V)ASSI is
                        // invalid now (TS 100 392-2 clause 16.4.7.1).
                        if let Some(v) = self.visitors.remove(issi) {
                            self.config.state_write().multi_network.visitors.remove(&issi);
                            tracing::info!("MM: visitor {}:{} left, (V)ASSI {} released", v.mni, v.issi, issi);
                        }
                        self.recovery_mark_dirty();
                    }
                    SapMsgInner::MmSubscriberUpdate(update) => {
                        // CMCE can ask MM to deregister an MS (e.g. kick from dashboard)
                        if update.action == BrewSubscriberAction::Deregister {
                            let issi = update.issi;
                            tracing::info!(
                                "MM: kicking ISSI {} â€” sending D-LOCATION-UPDATE-COMMAND to force re-registration",
                                issi
                            );
                            // D-LOCATION-UPDATE-COMMAND forces the terminal to immediately
                            // send a new U-LOCATION-UPDATING-DEMAND, effectively re-registering.
                            // This is cleaner than a reject: the terminal stays on the network
                            // but goes through a full re-registration cycle.
                            //
                            // handle = 0: the L2 handle is inert in this stack. MLE addresses
                            // downlink MM PDUs purely by ISSI on the connectionless MCCH
                            // (mle_bs.rs: rx_lmm_mle_unitdata_req discards prim.handle), and the
                            // uplink ind hardcodes handle 0 (mle_bs.rs:132), so last_handle is
                            // always 0 anyway. The COMMAND reaches the camped radio by its ISSI.
                            // (NB: this means whatever makes FH-BUG-028 vendor-specific is NOT the
                            // handle â€” that root cause is still open.)
                            self.clear_registration_transients(issi);
                            self.send_d_location_update_command(queue, issi, 0);
                            let groups: Vec<u32> = self
                                .client_mgr
                                .get_client_by_issi(issi)
                                .map(|c| c.groups.iter().copied().collect())
                                .unwrap_or_default();
                            if !groups.is_empty() {
                                self.emit_subscriber_update(queue, issi, groups, BrewSubscriberAction::Deaffiliate);
                            }
                            self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
                            self.client_mgr.remove_client(issi);
                            self.deregister_subscriber(issi);
                            self.recovery_mark_dirty();
                        }
                    }
                    SapMsgInner::MmMsDisable { issi, disable } => self.do_ms_disable(queue, issi, disable),
                    SapMsgInner::MmDgnaRequest {
                        issi,
                        gssi,
                        mnemonic,
                        attachment_mode,
                        attach,
                    } => {
                        // Dashboard-originated DGNA, forwarded by CMCE (the dashboard control channel
                        // terminates there). The group machinery lives here in MM.
                        self.do_dgna(queue, issi, gssi, mnemonic, attachment_mode, attach);
                    }
                    _ => {
                        tracing::warn!("mm_bs: unexpected Control message from {:?}", message.src);
                    }
                }
            }
            _ => {
                tracing::warn!("MM: unexpected SAP {:?}, ignoring", message.sap);
            }
        }
    }
}

impl MmBs {
    /// Selective SwMI-initiated LU for one ISSI (ETSI EN 300 392-2 §16.4.4 / TIP interrogation).
    /// Rate-limited with the same cooldown as reactive recovery so a burst of failed Brew setups
    /// does not flood the MCCH. Unlike reactive recovery, the ISSI may already be known locally.
    fn rx_request_location_update(&mut self, queue: &mut MessageQueue, issi: u32) {
        let cfg = self.config.config();
        let rec = &cfg.recovery;
        let cooldown = std::time::Duration::from_secs(rec.reactive_cooldown_secs);
        let now = std::time::Instant::now();
        if let Some(&last) = self.reactive_recovery_cooldown.get(&issi) {
            if now.duration_since(last) < cooldown {
                tracing::debug!(
                    "mm_bs: MmRequestLocationUpdate issi={} suppressed (cooldown)",
                    issi
                );
                return;
            }
        }
        if self.reactive_recovery_cooldown.len() >= REACTIVE_RECOVERY_COOLDOWN_CAP {
            self.reactive_recovery_cooldown.retain(|_, t| now.duration_since(*t) < cooldown);
        }
        self.reactive_recovery_cooldown.insert(issi, now);

        tracing::info!(
            "mm_bs: selective D-LOCATION-UPDATE-COMMAND for ISSI {} (Brew soft-recovery / on-demand)",
            issi
        );
        self.send_d_location_update_command(queue, issi, 0);
    }
}

#[cfg(test)]
mod ee_tests {
    use super::*;
    use tetra_core::TdmaTime;

    #[test]
    fn grant_energy_saving_produces_spec_valid_start_point() {
        // ETSI Table 16.40: Frame Number âˆˆ 1..=18, Multiframe Number âˆˆ 1..=60 (MN=0 is reserved
        // ONLY for StayAlive). The old (issi/18)%cycle formula produced MN=0 for half the radios â€”
        // an invalid anchor a conformant radio rejects (FH-BUG-034). Every active grant must now be
        // valid AND its start point must itself be a wake frame in the matching gating window.
        for mode in [
            EnergySavingMode::Eg1,
            EnergySavingMode::Eg2,
            EnergySavingMode::Eg3,
            EnergySavingMode::Eg5,
            EnergySavingMode::Eg7,
        ] {
            for issi in [1u32, 2, 17, 18, 19, 2260596, 2269000, 9_999_999] {
                let esi = MmBs::grant_energy_saving(issi, mode);
                let frame = esi.frame_number.expect("active EE carries a frame number");
                let mframe = esi.multiframe_number.expect("active EE carries a multiframe number");
                assert!((1..=18).contains(&frame), "FN {frame} out of 1..=18 (issi {issi}, {mode:?})");
                assert!((1..=60).contains(&mframe), "MN {mframe} out of 1..=60 (issi {issi}, {mode:?})");
                let cycle = crate::mm::components::client_state::ee_cycle_frames(esi.energy_saving_mode).expect("active EE has a cycle");
                assert!(
                    TdmaTime {
                        h: 0,
                        m: mframe,
                        f: frame,
                        t: 1
                    }
                    .in_ee_monitoring_window(frame, mframe, cycle),
                    "start point ({frame},{mframe}) must be open for cycle {cycle} (issi {issi}, {mode:?})"
                );
            }
        }
    }

    #[test]
    fn grant_energy_saving_stay_alive_and_eg4_7_capping() {
        // StayAlive â†’ no monitoring window.
        let esi = MmBs::grant_energy_saving(42, EnergySavingMode::StayAlive);
        assert_eq!(esi.energy_saving_mode, EnergySavingMode::StayAlive);
        assert!(esi.frame_number.is_none() && esi.multiframe_number.is_none());
        // Eg4..Eg7 capped to Eg3 to bound call-setup latency.
        for mode in [
            EnergySavingMode::Eg4,
            EnergySavingMode::Eg5,
            EnergySavingMode::Eg6,
            EnergySavingMode::Eg7,
        ] {
            assert_eq!(MmBs::grant_energy_saving(42, mode).energy_saving_mode, EnergySavingMode::Eg3);
        }
        // Eg1..Eg3 granted as requested.
        for mode in [EnergySavingMode::Eg1, EnergySavingMode::Eg2, EnergySavingMode::Eg3] {
            assert_eq!(MmBs::grant_energy_saving(42, mode).energy_saving_mode, mode);
        }
    }
}

// ─────────────────────── Air-interface authentication (EN 300 392-7) ───────────────────────
impl MmBs {
    /// A follow-up location update right after an authenticated registration needs no new challenge:
    /// authentication at registration is SwMI-initiated (EN 300 392-7 clause 4.4.2) and nothing
    /// requires it on every location update. Accepted only while the radio is registered with a key from that
    /// authentication, and only with proof of the key: encrypted under it within one T354, or in
    /// clear within the few seconds of `AUTH_PASS_GRACE` (a clear update proves nothing, but it can
    /// only re-register the same ISSI here).
    ///
    /// A demand location update (the answer to the station's own D-LOCATION UPDATE COMMAND, e.g.
    /// a presence check) that arrives encrypted from a registered radio is not challenged again
    /// until the periodic registration interval (T351) has passed since its last authentication:
    /// it proves the key it already holds, and every challenge in a class 3 cell replaces the DCK
    /// ("authentication should be carried out using a previously established encryption key where
    /// possible", EN 300 392-7 clause 4.4.2.0). With presence checks every 30 s the radio was
    /// re-keyed every 30 s, and each re-key is a moment where a lost LLC ACK splits the keys.
    fn recently_authenticated(&self, issi: u32, location_update_type: LocationUpdateType, held: &SapMsg) -> bool {
        let Some(at) = self.registration_authenticated.get(&issi) else { return false };
        if !self.dck.contains_key(&issi) || !self.config.state_read().subscribers.is_registered(issi) {
            return false;
        }
        let encrypted = matches!(&held.msg, SapMsgInner::LmmMleUnitdataInd(p) if p.encrypted);
        let holdoff = if !encrypted {
            AUTH_PASS_GRACE
        } else if location_update_type == LocationUpdateType::DemandLocationUpdating {
            let t351 = Duration::from_secs(self.config.config().cell.periodic_registration_secs as u64);
            REAUTH_HOLDOFF_ENCRYPTED.max(t351)
        } else {
            REAUTH_HOLDOFF_ENCRYPTED
        };
        at.elapsed() < holdoff
    }

    /// Decide whether a registering radio must authenticate first. Returns true when the
    /// registration has been taken over (challenge sent and the message held, or rejected).
    fn authentication_gate(
        &mut self,
        queue: &mut MessageQueue,
        issi: u32,
        handle: u32,
        location_update_type: LocationUpdateType,
        address_extension: Option<u64>,
        embedded_rand2: Option<[u8; 10]>,
        held: SapMsg,
    ) -> bool {
        let (mode, k) = {
            let cfg = self.config.config();
            // A visitor's K lives in its home network (authentication at migration is not
            // implemented): it is a radio without a key here.
            let k = if self.visitors.is_visitor(issi) { None } else { cfg.security.subscriber_k(issi).copied() };
            (cfg.security.authentication, k)
        };
        if mode == AuthenticationMode::Off {
            return false;
        }
        // Just authenticated: let the replayed registration through.
        if self.auth_passed.get(&issi).is_some_and(|t| t.elapsed() < AUTH_PASS_GRACE) {
            self.auth_passed.remove(&issi);
            return false;
        }
        if self.recently_authenticated(issi, location_update_type, &held) {
            tracing::info!("MM: ISSI {} authenticated moments ago — accepting its follow-up location update without a new challenge", issi);
            return false;
        }
        let Some(k) = k else {
            if mode == AuthenticationMode::Required {
                tracing::warn!("MM: ISSI {} has no authentication key and authentication is required — rejecting registration", issi);
                Self::send_d_location_update_reject_cause(queue, issi, handle, location_update_type, address_extension, RejectCause::IllegalMs);
                return true;
            }
            tracing::debug!("MM: ISSI {} has no authentication key — registering unauthenticated (authentication = optional)", issi);
            return false;
        };
        if let Some((p, _)) = self.auth_ack_pending.get_mut(&issi) {
            if p.started.elapsed() < T354 { p.held = Some(held); return true; }
        }
        if let Some(p) = self.auth_result_pending.get_mut(&issi) {
            if p.started.elapsed() < T354 { p.held = Some(held); return true; }
        }
        // A challenge is already out: keep the newest registration to replay, don't re-challenge.
        if let Some(p) = self.auth_pending.get_mut(&issi)
            && p.started.elapsed() < T354
        {
            p.held = Some(held);
            return true;
        }
        self.auth_pending.remove(&issi);
        self.auth_result_pending.remove(&issi);
        self.auth_ack_pending.remove(&issi);
        if let Some(rand2) = embedded_rand2 {
            self.answer_authentication_demand(queue, issi, handle, UAuthenticationDemand { rand2, proprietary: None }, true);
            if let Some(pending) = self.auth_pending.get_mut(&issi) { pending.held = Some(held); }
            return true;
        }
        let challenge = MsChallenge::new(&AuthKey(k));
        let pdu = DAuthenticationDemand { rand1: challenge.rand1, rs: challenge.rs, proprietary: None };
        tracing::info!("MM: challenging ISSI {} (D-AUTHENTICATION DEMAND)", issi);
        self.send_auth_pdu(queue, issi, handle, "DAuthenticationDemand", |b| pdu.to_bitbuf(b));
        self.auth_pending.insert(issi, PendingAuth { challenge, dck2: None, handle, held: Some(held), started: Instant::now() });
        self.sc3_phase(issi, "challenge");
        true
    }

    /// U-AUTHENTICATION: dispatch on the sub-type that follows the PDU type.
    fn rx_u_authentication(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let issi = prim.received_address.ssi;
        let handle = prim.handle;
        let Some(sub_type) = peek_sub_type(&prim.sdu) else {
            tracing::warn!("MM: truncated U-AUTHENTICATION from ISSI {}", issi);
            return;
        };
        match sub_type {
            AuthenticationSubType::Response => match UAuthenticationResponse::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_authentication_response(queue, issi, handle, pdu),
                Err(e) => tracing::warn!("MM: bad U-AUTHENTICATION RESPONSE from ISSI {}: {:?}", issi, e),
            },
            AuthenticationSubType::Demand => match UAuthenticationDemand::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_authentication_demand(queue, issi, handle, pdu),
                Err(e) => tracing::warn!("MM: bad U-AUTHENTICATION DEMAND from ISSI {}: {:?}", issi, e),
            },
            AuthenticationSubType::Result => match UAuthenticationResult::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_authentication_result(queue, issi, handle, prim.rx_ack.clone(), pdu),
                Err(e) => tracing::warn!("MM: bad U-AUTHENTICATION RESULT from ISSI {}: {:?}", issi, e),
            },
            AuthenticationSubType::Reject => match UAuthenticationReject::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_authentication_reject(queue, issi, handle, pdu),
                Err(e) => tracing::warn!("MM: bad U-AUTHENTICATION REJECT from ISSI {}: {:?}", issi, e),
            },
        }
    }

    /// The radio answers our challenge (clause 4.1.2), possibly adding its own (4.1.4).
    /// Tell the dashboard (and other telemetry consumers) that this radio proved its K.
    fn notify_authenticated(&self, issi: u32) {
        if let Some(sink) = &self.telemetry {
            sink.send(crate::net_telemetry::TelemetryEvent::MsSecurity { issi, authenticated: Some(true), encrypting: None });
        }
    }

    fn rx_u_authentication_response(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, pdu: UAuthenticationResponse) {
        let Some(pending) = self.auth_pending.remove(&issi) else {
            tracing::warn!("MM: U-AUTHENTICATION RESPONSE from ISSI {} but no challenge is outstanding — ignored", issi);
            return;
        };
        if pending.started.elapsed() >= T354 || pending.dck2.is_some() {
            self.sc3_phase(issi, if pending.started.elapsed() >= T354 { "timeout" } else { "failed" });
            if let Some(held) = pending.held { self.reject_held_registration(queue, issi, handle, held); }
            return;
        }
        let dck1 = pending.challenge.verify(&pdu.res1);
        let r1 = dck1.is_some();
        // Mutual: the radio challenged us with RAND2 under the same RS.
        let (res2, dck2) = match (pdu.rand2, self.subscriber_key(issi)) {
            (Some(rand2), Some(k)) => {
                let r = answer_ms_challenge(&k, &pending.challenge.rs, &rand2);
                (Some(r.res2), Some(r.dck2))
            }
            _ => (None, None),
        };
        let result = DAuthenticationResult { r1, res2, proprietary: None };
        let result_receipt = (self.is_class3() && r1 && res2.is_none() && pending.held.is_none()).then(TxReporter::new);
        // Combined registration carries final R1 in D-LOCATION UPDATE ACCEPT (clause A.7.1), in
        // every security class; a separate RESULT is only needed for a failure, for RES2 (made
        // mutual by the MS) or outside a registration.
        if !r1 || res2.is_some() || pending.held.is_none() {
            self.send_auth_pdu_reported(queue, issi, handle, "DAuthenticationResult", result_receipt.clone(), |b| result.to_bitbuf(b));
        }
        if r1 {
            tracing::info!("MM: ISSI {} authenticated{}", issi, if res2.is_some() { " (mutual)" } else { "" });
            let dck = derive_dck(dck1.as_ref(), dck2.as_ref());
            if res2.is_some() && self.is_class3() {
                // Wait for the MS's R2 verdict before publishing a mutually derived key.
                self.auth_result_pending.insert(issi, PendingAuthResult { uplink_ack: false, dck, held: pending.held, started: Instant::now() });
                self.sc3_phase(issi, "awaiting_r2");
            } else if let Some(receipt) = result_receipt {
                self.auth_ack_pending.insert(issi, (PendingAuthResult { uplink_ack: false, dck, held: pending.held, started: Instant::now() }, receipt));
                self.sc3_phase(issi, "awaiting_result_ack");
            } else {
                self.complete_authentication(queue, issi, dck, pending.held);
            }
        } else {
            self.sc3_phase(issi, "failed");
            tracing::warn!("MM: ISSI {} FAILED authentication (wrong RES1) — registration rejected", issi);
            if let Some(held) = pending.held {
                self.reject_held_registration(queue, issi, handle, held);
            }
        }
    }

    /// The radio challenges us (clause 4.1.3): answer with RES2 and, if configured, challenge
    /// back so the exchange becomes mutual.
    fn rx_u_authentication_demand(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, pdu: UAuthenticationDemand) {
        self.answer_authentication_demand(queue, issi, handle, pdu, false);
    }

    /// `in_registration`: the challenge came as RAND2 in the Authentication uplink of a location
    /// update the station holds. The registration needs the radio authenticated, so the exchange
    /// is always made mutual there (EN 300 392-7 Figure 4.27: D-AUTHENTICATION RESPONSE with RAND1
    /// and RS, U-AUTHENTICATION RESULT with RES1, R1 in the accept). One-way, the held
    /// registration had nothing to wait for and was never answered.
    fn answer_authentication_demand(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, pdu: UAuthenticationDemand, in_registration: bool) {
        // Do not overlap a standalone rekey with an unfinished registration.
        self.process_pending_ciphering();
        if self.is_class3() && self.pending_ciphering.contains_key(&issi) {
            tracing::debug!("MM: ISSI {} authentication deferred until registration ACK", issi);
            return;
        }
        let mutual = self.config.config().security.mutual_authentication || self.is_class3() || in_registration;
        if self.auth_pending.contains_key(&issi) || self.auth_result_pending.contains_key(&issi) || self.auth_ack_pending.contains_key(&issi) {
            tracing::debug!("MM: authentication already in progress for ISSI {}; keeping current exchange", issi);
            return;
        }
        let Some(k) = self.subscriber_key(issi) else {
            tracing::info!("MM: ISSI {} asked us to authenticate but has no key configured — D-AUTHENTICATION REJECT", issi);
            let reject = DAuthenticationReject { reject_reason: AuthenticationRejectReason::AuthenticationNotSupported };
            self.send_auth_pdu(queue, issi, handle, "DAuthenticationReject", |b| reject.to_bitbuf(b));
            return;
        };
        let rs = random_nonce();
        let answer = answer_ms_challenge(&k, &rs, &pdu.rand2);
        let rand1 = if mutual {
            let challenge = MsChallenge::with_nonces(&k, rs, random_nonce());
            let rand1 = challenge.rand1;
            self.auth_pending.insert(issi, PendingAuth { challenge, dck2: Some(answer.dck2), handle, held: None, started: Instant::now() });
            self.sc3_phase(issi, "challenge");
            Some(rand1)
        } else {
            if !self.is_class3() { self.dck.insert(issi, derive_dck(None, Some(&answer.dck2))); }
            None
        };
        tracing::info!("MM: answering ISSI {}'s challenge (D-AUTHENTICATION RESPONSE{})", issi, if mutual { ", mutual" } else { "" });
        let response = DAuthenticationResponse { rs, res2: answer.res2, rand1, proprietary: None };
        self.send_auth_pdu(queue, issi, handle, "DAuthenticationResponse", |b| response.to_bitbuf(b));
    }

    /// The radio's verdict on our RES2 and, in a mutual exchange it started, its RES1.
    fn rx_u_authentication_result(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, rx_ack: Option<tetra_core::tx_receipt::RxAck>, pdu: UAuthenticationResult) {
        if let Some(mut pending) = self.auth_result_pending.remove(&issi) {
            if pdu.r2 && pdu.res1.is_none() && pending.started.elapsed() < T354 {
                let Some(ack) = rx_ack else {
                    self.sc3_phase(issi, "failed");
                    tracing::warn!("MM: SC3 final R2 from ISSI {} lacks acknowledged transport", issi);
                    return;
                };
                ack.require_standalone();
                pending.uplink_ack = true;
                self.auth_ack_pending.insert(issi, (pending, ack.transmitted));
                self.sc3_phase(issi, "awaiting_result_ack");
                self.process_authentication_acks(queue);
            } else {
                self.sc3_phase(issi, "failed");
                if let Some(held) = pending.held { self.reject_held_registration(queue, issi, handle, held); }
            }
            return;
        }
        if !pdu.r2 {
            self.sc3_phase(issi, "failed");
            tracing::warn!("MM: ISSI {} reports our authentication FAILED (R2 = false)", issi);
            if let Some(pending) = self.auth_pending.remove(&issi) {
                if let Some(held) = pending.held { self.reject_held_registration(queue, issi, handle, held); }
            }
            return;
        }
        let Some(res1) = pdu.res1 else {
            return;
        };
        let Some(pending) = self.auth_pending.remove(&issi) else {
            tracing::warn!("MM: U-AUTHENTICATION RESULT with RES1 from ISSI {} but no challenge is outstanding", issi);
            return;
        };
        if pending.started.elapsed() >= T354 || pending.dck2.is_none() {
            self.sc3_phase(issi, if pending.started.elapsed() >= T354 { "timeout" } else { "failed" });
            if let Some(held) = pending.held { self.reject_held_registration(queue, issi, handle, held); }
            return;
        }
        let dck1 = pending.challenge.verify(&res1);
        let r1 = dck1.is_some();
        let result = DAuthenticationResult { r1, res2: None, proprietary: None };
        if r1 && pending.held.is_some() {
            // Embedded RAND2 (Figure 4.27): the accept carries R1 in every class; in class 3 it
            // also gates DCK activation on its ACK.
            self.complete_authentication(queue, issi, derive_dck(dck1.as_ref(), pending.dck2.as_ref()), pending.held);
        } else {
            let receipt = TxReporter::new();
            self.send_auth_pdu_reported(queue, issi, handle, "DAuthenticationResult", Some(receipt.clone()), |b| result.to_bitbuf(b));
            if r1 {
                let dck = derive_dck(dck1.as_ref(), pending.dck2.as_ref());
                if self.is_class3() {
                    self.auth_ack_pending.insert(issi, (PendingAuthResult { uplink_ack: false, dck, held: pending.held, started: Instant::now() }, receipt));
                    self.sc3_phase(issi, "awaiting_result_ack");
                } else { self.complete_authentication(queue, issi, dck, pending.held); }
            } else {
                self.sc3_phase(issi, "failed");
                if let Some(held) = pending.held { self.reject_held_registration(queue, issi, handle, held); }
            }
        }
    }

    /// The radio refuses to authenticate.
    fn rx_u_authentication_reject(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, pdu: UAuthenticationReject) {
        let mode = self.config.config().security.authentication;
        tracing::warn!("MM: ISSI {} rejected authentication ({:?})", issi, pdu.reject_reason);
        self.sc3_phase(issi, "failed");
        let held = self.auth_pending.remove(&issi).and_then(|p| p.held)
            .or_else(|| self.auth_result_pending.remove(&issi).and_then(|p| p.held))
            .or_else(|| self.auth_ack_pending.remove(&issi).and_then(|(p, _)| p.held));
        self.auth_result_pending.remove(&issi);
        self.auth_ack_pending.remove(&issi);
        if let Some(held) = held {
            if mode == AuthenticationMode::Required {
                self.reject_held_registration(queue, issi, handle, held);
            } else {
                tracing::info!("MM: ISSI {} registers unauthenticated (authentication = optional)", issi);
                self.auth_passed.insert(issi, Instant::now());
                self.rx_u_location_update_demand_replay(queue, held);
            }
        }
    }

    /// Give up on exchanges that have outrun T354 and forget stale passes.
    fn expire_authentication(&mut self) {
        let stale: Vec<_> = self.auth_result_pending.iter().filter(|(_, p)| p.started.elapsed() >= T354).map(|(&i, _)| i).collect();
        for issi in stale { self.auth_result_pending.remove(&issi); self.sc3_phase(issi, "timeout"); }
        let stale: Vec<_> = self.cck_pending.iter().filter(|(_, t)| t.elapsed() >= T_OTAR_RESULT).map(|(&i, _)| i).collect();
        for issi in stale {
            self.cck_pending.remove(&issi);
            let registration = self.config.state_read().sc3_status.get(&issi)
                .is_some_and(|s| s.cck == "registration_sent");
            self.sc3_cck(issi, if registration { "registration_unconfirmed" } else { "unconfirmed" });
        }
        let expired: Vec<u32> = self.auth_pending.iter().filter(|(_, p)| p.started.elapsed() > T354).map(|(i, _)| *i).collect();
        for issi in expired {
            tracing::warn!("MM: authentication of ISSI {} timed out (T354) — no response to the challenge", issi);
            self.auth_pending.remove(&issi);
            self.sc3_phase(issi, "timeout");
        }
        self.auth_passed.retain(|_, t| t.elapsed() < AUTH_PASS_GRACE);
        self.registration_authenticated.retain(|_, t| t.elapsed() < REAUTH_HOLDOFF_ENCRYPTED);
        self.registration_encryption.retain(|issi, _| {
            self.auth_pending.contains_key(issi) || self.auth_result_pending.contains_key(issi)
                || self.auth_ack_pending.contains_key(issi) || self.pending_ciphering.contains_key(issi)
        });
    }

    fn process_authentication_acks(&mut self, queue: &mut MessageQueue) {
        let ready: Vec<_> = self.auth_ack_pending.iter().filter_map(|(&issi, (p, receipt))| {
            (receipt.is_in_final_state() || p.started.elapsed() >= T354).then_some(issi)
        }).collect();
        for issi in ready {
            let (p, receipt) = self.auth_ack_pending.remove(&issi).unwrap();
            // Every entry here carries R1 = success. Its DCK is valid after the last repeat of the
            // RESULT even when the radio's LLC ACK is lost (EN 300 392-7 clause 4.5.5.1).
            let repeats_spent = !p.uplink_ack && receipt.get_state() == TxState::Lost;
            if (receipt.is_acknowledged() || repeats_spent || (p.uplink_ack && receipt.get_state() == TxState::Transmitted))
                && p.started.elapsed() < T354 {
                if repeats_spent {
                    tracing::warn!(
                        "MM: ISSI {} sent no LLC ACK for D-AUTHENTICATION RESULT (R1); switching to the new DCK after its last repeat (EN 300 392-7 clause 4.5.5.1)",
                        issi
                    );
                }
                self.complete_confirmed_authentication(queue, issi, p.dck, p.held);
            } else {
                self.sc3_phase(issi, "timeout");
                tracing::warn!("MM: SC3 authentication result not acknowledged for ISSI {}; retaining old DCK", issi);
            }
        }
    }

    fn sc3_phase(&self, issi: u32, phase: &'static str) {
        if self.is_class3() && self.subscriber_key(issi).is_some() {
            self.config.state_write().sc3_status.entry(issi).or_default().phase = phase;
            tracing::debug!("MM: SC3 ISSI {} state {}", issi, phase);
        }
    }

    fn sc3_cck(&self, issi: u32, status: &'static str) {
        if self.is_class3() && self.subscriber_key(issi).is_some() {
            self.config.state_write().sc3_status.entry(issi).or_default().cck = status;
        }
    }

    fn is_class3(&self) -> bool {
        self.config.config().security.aie.as_ref().is_some_and(|a| a.class3.is_some())
    }

    /// Final RESULT's ACK is the DCK switch point, even inside an encrypted
    /// location update. Clear/encrypted MODE still changes only at LU-ACCEPT ACK.
    fn complete_confirmed_authentication(&mut self, queue: &mut MessageQueue, issi: u32, dck: SecCipherKey, held: Option<SapMsg>) {
        if self.is_class3() && self.config.state_read().subscribers.encrypted(issi) == Some(true)
            && self.registration_encryption.get(&issi).copied().unwrap_or(true) {
            self.config.state_write().sc3_dcks.insert(issi, tetra_config::bluestation::CipherKey(dck.0));
            tracing::info!("MM: SC3 ISSI {} DCK changed after authentication RESULT ACK", issi);
        }
        self.complete_authentication(queue, issi, dck, held);
    }

    fn complete_authentication(&mut self, queue: &mut MessageQueue, issi: u32, dck: SecCipherKey, held: Option<SapMsg>) {
        self.dck.insert(issi, dck);
        self.notify_authenticated(issi);
        if let Some(held) = held {
            // One internal replay only; standalone authentication must not give
            // a subsequent, independent location update a five-second bypass.
            self.auth_passed.insert(issi, Instant::now());
            self.r1_for_accept.insert(issi, Instant::now());
            self.registration_authenticated.insert(issi, Instant::now());
            self.rx_u_location_update_demand_replay(queue, held);
        } else if self.is_class3() {
            // Standalone authentication is completed only after final RESULT's LLC ACK.
            let dck = self.dck.get(&issi).unwrap();
            self.config.state_write().sc3_dcks.insert(issi, tetra_config::bluestation::CipherKey(dck.0));
            self.sc3_phase(issi, "active");
        }
    }

    fn cck_information(&self, issi: u32) -> Option<CckInformation> {
        self.cck_information_for_key(self.dck.get(&issi)?)
    }

    fn cck_information_for_key(&self, dck: &SecCipherKey) -> Option<CckInformation> {
        let cfg = self.config.config();
        let sc3 = cfg.security.aie.as_ref()?.class3.as_ref()?;
        Some(CckInformation {
            cck_id: sc3.cck_id, future: false,
            sealed: tetra_security::taa1::ta31(&sc3.cck.0, sc3.cck_id, &dck.0),
            locations: CckLocations::List(vec![cfg.cell.location_area]), next_sealed: None,
        })
    }

    fn subscriber_key(&self, issi: u32) -> Option<AuthKey> {
        self.config.config().security.subscriber_k(issi).map(|k| AuthKey(*k))
    }

    // ───────────── OTAR: static cipher key delivery (EN 300 392-7 clause 4.5.2) ─────────────

    fn notify_otar(&self, issi: u32, sckn: u8, sck_vn: u16, status: &str) {
        if let Some(sink) = &self.telemetry {
            sink.send(crate::net_telemetry::TelemetryEvent::OtarSck { issi, sckn, sck_vn, status: status.to_string() });
        }
    }

    /// Send the cell's SCK to one radio, sealed under a fresh session key derived from the
    /// radio's K (clause 4.5.2.2): KSO = TA41(K, RSO), SSCK = TA51(SCK, SCK-VN, KSO, SCKN).
    /// Works whether or not the cell runs class 2 yet (`class = 1` keeps the key staged), so a fleet
    /// can be keyed before encryption is switched on.
    fn otar_sck_provide(&mut self, queue: &mut MessageQueue, issi: u32, why: &str) {
        let cfg = self.config.config();
        let Some(aie) = cfg.security.aie.as_ref().filter(|a| a.class3.is_none()) else {
            tracing::warn!("MM: OTAR to ISSI {} ({}) refused — no SCK configured under [security.aie]", issi, why);
            self.notify_otar(issi, 0, 0, "no SCK configured");
            return;
        };
        let Some(k) = self.subscriber_key(issi) else {
            tracing::warn!("MM: OTAR to ISSI {} ({}) refused — no authentication key K on file for it", issi, why);
            self.notify_otar(issi, aie.sckn, aie.sck_vn, "no K on file for this radio");
            return;
        };
        if !self.client_mgr.client_is_known(issi) {
            tracing::warn!("MM: OTAR to ISSI {} ({}) — radio is not registered on this cell", issi, why);
            self.notify_otar(issi, aie.sckn, aie.sck_vn, "radio not registered");
            return;
        }
        let rso = random_nonce();
        let kso = ta41(&k.0, &rso);
        // SCKN on air is the SCK number itself, 0-31 (clause A.8.70).
        let sckn_air = aie.sckn & 0x1f;
        let ssck = ta51(&aie.sck.0, aie.sck_vn, &kso, sckn_air);
        let pdu = DOtarSckProvide {
            ack_required: true,
            explicit_response: true,
            max_response_timer: 0,
            session_key: OtarSessionKey::Individual { rso },
            keys: vec![SckKeyAndIdentifier { sckn: sckn_air, sck_vn: aie.sck_vn, dmo: false, ssck }],
            ksg_number: aie.ksg.saturating_sub(1),
            otar_retry_interval: 0,
            address_extension: None,
            proprietary: None,
        };
        tracing::info!("MM: OTAR ({}) — sending {} SCK {} v{} to ISSI {}", why, format!("TEA{}", aie.ksg), aie.sckn, aie.sck_vn, issi);
        self.send_auth_pdu(queue, issi, 0, "DOtarSckProvide", |b| pdu.to_bitbuf(b));
        self.otar_pending.insert(issi, PendingOtar { sckn: aie.sckn, sck_vn: aie.sck_vn, started: Instant::now() });
        self.notify_otar(issi, aie.sckn, aie.sck_vn, "sent");
    }

    /// Explicit CCK delivery must use a stable, authenticated, active DCK.
    /// In particular, do not seal with a candidate during a registration/rekey.
    fn cck_delivery_key(&self, issi: u32) -> Option<SecCipherKey> {
        if !self.is_class3() || self.auth_pending.contains_key(&issi)
            || self.auth_result_pending.contains_key(&issi) || self.auth_ack_pending.contains_key(&issi)
            || self.pending_ciphering.contains_key(&issi) { return None; }
        let state = self.config.state_read();
        if !state.subscribers.is_registered(issi) || state.subscribers.encrypted(issi) != Some(true)
            || state.sc3_status.get(&issi).is_none_or(|s| s.phase != "active") { return None; }
        state.sc3_dcks.get(&issi).map(|k| SecCipherKey(k.0))
    }

    fn otar_cck_provide(&mut self, queue: &mut MessageQueue, issi: u32) {
        let Some(dck) = self.cck_delivery_key(issi) else {
            tracing::warn!("MM: CCK OTAR refused for ISSI {}: complete SC3 registration/authentication first", issi);
            return;
        };
        // One explicit transfer at a time. A combined registration delivery may
        // be followed by an explicit request for the radio's provision result.
        if self.cck_pending.get(&issi).is_some_and(|t| t.elapsed() < T_OTAR_RESULT)
            && self.config.state_read().sc3_status.get(&issi).is_some_and(|s| s.cck == "sent") {
            tracing::debug!("MM: CCK OTAR already pending for ISSI {}", issi);
            return;
        }
        let pdu = DOtarCckProvide { cck: self.cck_information_for_key(&dck) };
        if pdu.cck.is_none() { return; }
        self.cck_pending.insert(issi, Instant::now());
        self.sc3_cck(issi, "sent");
        self.send_auth_pdu(queue, issi, 0, "DOtarCckProvide", |b| pdu.to_bitbuf(b));
        tracing::info!("MM: explicit CCK OTAR to ISSI {}; awaiting U-OTAR CCK RESULT", issi);
    }

    fn rx_u_otar(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        let SapMsgInner::LmmMleUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let issi = prim.received_address.ssi;
        let handle = prim.handle;
        let Some(sub_type) = otar_sck::peek_sub_type(&prim.sdu) else {
            tracing::warn!("MM: truncated U-OTAR from ISSI {}", issi);
            return;
        };
        match sub_type {
            OtarSubType::CckDemandProvide => match UOtarCckDemand::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => {
                    // OTAR outside the combined registration uses the active key, never
                    // a newly derived key still awaiting its registration ACK.
                    let active = if prim.encrypted { self.cck_delivery_key(issi) } else { None };
                    let cck = if pdu.location_area == self.config.config().cell.location_area {
                        active.as_ref().and_then(|k| self.cck_information_for_key(k))
                    } else { None };
                    if cck.is_some() { self.cck_pending.insert(issi, Instant::now()); self.sc3_cck(issi, "sent"); }
                    let pdu = DOtarCckProvide { cck };
                    self.send_auth_pdu(queue, issi, handle, "DOtarCckProvide", |b| pdu.to_bitbuf(b));
                },
                Err(e) => tracing::warn!("MM: invalid CCK demand from {}: {:?}", issi, e),
            },
            OtarSubType::CckResultReject => match UOtarCckResult::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) if prim.encrypted && self.cck_delivery_key(issi).is_some()
                    && self.cck_pending.remove(&issi).is_some() => {
                    if pdu.result == ProvisionResult::Accepted && pdu.future_result.is_none() {
                        self.sc3_cck(issi, "accepted");
                        tracing::info!("MM: ISSI {} accepted CCK", issi);
                    } else {
                        tracing::warn!("MM: ISSI {} rejected CCK: {:?}; removing SC3 state", issi, pdu.result);
                        self.clear_registration_transients(issi);
                        self.apply_ciphering_state(issi, None, None);
                        self.sc3_phase(issi, "failed");
                        self.sc3_cck(issi, "rejected");
                        if let Some(client) = self.client_mgr.remove_client(issi) {
                            if !client.groups.is_empty() {
                                self.emit_subscriber_update(queue, issi, client.groups.iter().copied().collect(), BrewSubscriberAction::Deaffiliate);
                            }
                            self.emit_subscriber_update(queue, issi, Vec::new(), BrewSubscriberAction::Deregister);
                        }
                        self.deregister_subscriber(issi);
                        self.recovery_mark_dirty();
                    }
                },
                Ok(_) => tracing::debug!("MM: unsolicited CCK result from {} ignored", issi),
                Err(e) => tracing::warn!("MM: invalid CCK result from {}: {:?}", issi, e),
            },
            OtarSubType::SckDemandProvide => match UOtarSckDemand::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_otar_sck_demand(queue, issi, handle, pdu),
                Err(e) => tracing::warn!("MM: bad U-OTAR SCK DEMAND from ISSI {}: {:?}", issi, e),
            },
            OtarSubType::SckResultReject => match UOtarSckResult::from_bitbuf(&mut prim.sdu) {
                Ok(pdu) => self.rx_u_otar_sck_result(issi, pdu),
                Err(e) => tracing::warn!("MM: bad U-OTAR SCK RESULT from ISSI {}: {:?}", issi, e),
            },
            other => tracing::info!("MM: U-OTAR {} from ISSI {} not supported (supported: SCK and current-LA CCK delivery)", other, issi),
        }
    }

    /// The radio asks for SCK(s) by number (clause 4.5.2.1): provide ours if it is among
    /// them, otherwise reject each requested number.
    fn rx_u_otar_sck_demand(&mut self, queue: &mut MessageQueue, issi: u32, handle: u32, pdu: UOtarSckDemand) {
        let cfg = self.config.config();
        let ours = cfg.security.aie.as_ref().filter(|a| a.class3.is_none()).map(|a| (a.sckn & 0x1f, a.ksg.saturating_sub(1)));
        tracing::info!(
            "MM: ISSI {} requests SCK(s) {:?} for KSG {}",
            issi,
            pdu.sckns.to_vec(),
            pdu.ksg_number
        );
        match ours {
            Some((sckn_air, ksg)) if pdu.sckns.contains(&sckn_air) && pdu.ksg_number == ksg && self.subscriber_key(issi).is_some() => {
                self.otar_sck_provide(queue, issi, "radio request");
            }
            _ => {
                let reason = match ours {
                    Some((_, ksg)) if pdu.ksg_number != ksg => OtarRejectReason::KsgNotSupported,
                    Some(_) if self.subscriber_key(issi).is_none() => OtarRejectReason::InvalidAddress,
                    Some(_) => OtarRejectReason::InvalidKeyNumber,
                    None => OtarRejectReason::KeyNotAvailable,
                };
                let rejected: Vec<(u8, OtarRejectReason)> = pdu.sckns.iter().take(7).map(|n| (*n, reason)).collect();
                if rejected.is_empty() {
                    return;
                }
                tracing::info!("MM: rejecting SCK request from ISSI {}: {:?}", issi, reason);
                let reject = DOtarSckReject { rejected, otar_retry_interval: 0, address_extension: None };
                self.send_auth_pdu(queue, issi, handle, "DOtarSckReject", |b| reject.to_bitbuf(b));
            }
        }
    }

    /// The radio reports whether it could unseal and store the key.
    fn rx_u_otar_sck_result(&mut self, issi: u32, pdu: UOtarSckResult) {
        let Some(pending) = self.otar_pending.get(&issi) else {
            tracing::warn!("MM: ignoring unsolicited U-OTAR SCK RESULT from ISSI {} (no delivery pending)", issi);
            return;
        };
        // We send exactly one SCK per DOtarSckProvide. A result naming another
        // SCK must not consume this transaction or be displayed as success.
        let [result] = pdu.results.as_slice() else {
            tracing::warn!(
                "MM: ignoring U-OTAR SCK RESULT from ISSI {} (expected one result for SCK {}, got {})",
                issi,
                pending.sckn,
                pdu.results.len()
            );
            return;
        };
        let sckn = result.sckn; // SCKN on air is the SCK number itself (0-31).
        if sckn != pending.sckn {
            tracing::warn!(
                "MM: ignoring U-OTAR SCK RESULT from ISSI {} for SCK {} (pending SCK {})",
                issi,
                sckn,
                pending.sckn
            );
            return;
        }
        let vn = pending.sck_vn;
        self.otar_pending.remove(&issi);
        match result.result {
            ProvisionResult::Accepted => {
                tracing::info!("MM: ISSI {} accepted SCK {} (version {})", issi, sckn, vn);
                self.notify_otar(issi, sckn, vn, "accepted");
            }
            other => {
                let detail = match result.current_sck_vn {
                    Some(cur) => format!("{} (radio holds version {})", other.describe(), cur),
                    None => other.describe().to_string(),
                };
                tracing::warn!("MM: ISSI {} did not take SCK {}: {}", issi, sckn, detail);
                self.notify_otar(issi, sckn, vn, &format!("failed: {detail}"));
            }
        }
    }

    fn expire_otar(&mut self) {
        let expired: Vec<(u32, u8, u16)> = self
            .otar_pending
            .iter()
            .filter(|(_, p)| p.started.elapsed() > T_OTAR_RESULT)
            .map(|(i, p)| (*i, p.sckn, p.sck_vn))
            .collect();
        for (issi, sckn, vn) in expired {
            tracing::warn!("MM: no U-OTAR SCK RESULT from ISSI {} for SCK {} within {:?}", issi, sckn, T_OTAR_RESULT);
            self.otar_pending.remove(&issi);
            self.notify_otar(issi, sckn, vn, "timeout: no result from the radio");
        }
    }

    /// Reject the registration that was held for an authentication that failed.
    fn reject_held_registration(&self, queue: &mut MessageQueue, issi: u32, handle: u32, held: SapMsg) {
        let SapMsgInner::LmmMleUnitdataInd(prim) = held.msg else {
            return;
        };
        let mut sdu = prim.sdu;
        let (lut, addr) = match ULocationUpdateDemand::from_bitbuf(&mut sdu) {
            Ok(p) => (p.location_update_type, p.address_extension),
            Err(_) => (LocationUpdateType::RoamingLocationUpdating, None),
        };
        Self::send_d_location_update_reject_cause(queue, issi, handle, lut, addr, RejectCause::IllegalMs);
    }

    /// Send one MM PDU to a radio over the acknowledged L2 service.
    fn send_auth_pdu<F>(&self, queue: &mut MessageQueue, issi: u32, handle: u32, what: &str, write: F)
    where
        F: FnOnce(&mut BitBuffer) -> Result<(), tetra_core::pdu_parse_error::PduParseErr>,
    {
        self.send_auth_pdu_reported(queue, issi, handle, what, None, write);
    }

    fn send_auth_pdu_reported<F>(&self, queue: &mut MessageQueue, issi: u32, handle: u32, what: &str, reporter: Option<TxReporter>, write: F)
    where
        F: FnOnce(&mut BitBuffer) -> Result<(), tetra_core::pdu_parse_error::PduParseErr>,
    {
        let mut sdu = BitBuffer::new_autoexpand(256);
        if let Err(e) = write(&mut sdu) {
            tracing::error!("MM: failed to encode {} for ISSI {}: {:?}", what, issi, e);
            return;
        }
        sdu.seek(0);
        tracing::debug!("-> {} to ISSI {}", what, issi);
        queue.push_back(SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mm,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LmmMleUnitdataReq(LmmMleUnitdataReq {
                sdu,
                handle,
                address: TetraAddress::issi(issi),
                layer2service: Layer2Service::Acknowledged,
                stealing_permission: false,
                stealing_repeats_flag: false,
                encryption_flag: false,
                encryption_override: if what == "DOtarCckProvide" { Some(true) }
                    else { self.registration_encryption.get(&issi).copied() },
                is_null_pdu: false,
                tx_reporter: reporter,
            }),
        });
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;
    use crate::net_telemetry::{TelemetryEvent, channel::telemetry_channel};

    fn station() -> (MmBs, crate::net_telemetry::channel::TelemetrySource) {
        station_linked(false)
    }

    fn station_linked(site_linked: bool) -> (MmBs, crate::net_telemetry::channel::TelemetrySource) {
        let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        cfg.cell.periodic_registration_secs = 3600;
        cfg.cell.presence_check_secs = 30;
        cfg.cell.presence_response_secs = 60;
        cfg.site_linked = site_linked;
        let shared = SharedConfig::from_parts(cfg, None);
        let (sink, events) = telemetry_channel();
        let mut mm = MmBs::new(shared, Some(sink), None);
        mm.registration_checks_rf_ready = true;
        mm.registration_check_last_tick = Some(Instant::now());
        (mm, events)
    }

    fn radio(mm: &mut MmBs, issi: u32) {
        mm.client_mgr.try_register_client(issi, true).unwrap();
        mm.config.state_write().subscribers.register(issi);
        mm.client_mgr.client_group_attach(issi, 268, true).unwrap();
    }

    #[test]
    fn ciphering_transition_without_group_report_waits_for_location_update_accept_llc_ack() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let cipher = CipheringParameters::class2(2, 3);
        let reporter = TxReporter::new();

        mm.replace_pending_ciphering(100, Some(cipher), reporter.clone());

        reporter.mark_transmitted();
        mm.process_pending_ciphering();
        assert!(
            mm.client_mgr.get_client_by_issi(100).and_then(|client| client.ciphering).is_none(),
            "ciphering must not change merely because the accept was transmitted"
        );
        assert!(!mm.config.state_read().subscribers.encrypted(100).unwrap_or(false));

        reporter.mark_acknowledged();
        mm.process_pending_ciphering();
        assert!(mm.client_mgr.get_client_by_issi(100).and_then(|client| client.ciphering).is_some());
        assert!(mm.config.state_read().subscribers.encrypted(100).unwrap_or(false));
    }

    #[test]
    fn sc2_sck_activates_on_accept_ack_without_group_report_completion() {
        for report_before_accept in [false, true] {
            let (mut mm, _) = station();
            radio(&mut mm, 100);
            let cipher = CipheringParameters::class2(2, 3);
            let accept_reporter = TxReporter::new();

            if report_before_accept {
                mm.mark_group_report_pending(100);
            }
            mm.replace_pending_ciphering(100, Some(cipher), accept_reporter.clone());
            if !report_before_accept {
                mm.mark_group_report_pending(100);
            }
            assert!(mm.group_report_in_flight.contains_key(&100));
            assert!(!mm.pending_ciphering.get(&100).unwrap().awaiting_group_report);

            // LLC transmission alone does not prove acknowledgement.
            accept_reporter.mark_transmitted();
            mm.process_pending_ciphering();
            assert!(!mm.config.state_read().subscribers.encrypted(100).unwrap_or(false));

            // SC2 SCK activation is independent of group-report completion.
            accept_reporter.mark_acknowledged();
            mm.process_pending_ciphering();
            assert!(mm.config.state_read().subscribers.encrypted(100).unwrap_or(false));
            assert!(mm.client_mgr.get_client_by_issi(100)
                .and_then(|client| client.ciphering).is_some());
            assert!(!mm.pending_ciphering.contains_key(&100));
            assert!(mm.group_report_in_flight.contains_key(&100));
            assert!(mm.prepare_group_report_completion(100).is_none());
            assert!(!mm.group_report_in_flight.contains_key(&100));
        }
    }

    #[test]
    fn expired_group_report_does_not_activate_pending_ciphering() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let cipher = CipheringParameters::class2(2, 3);
        let reporter = TxReporter::new();

        mm.replace_pending_ciphering(100, Some(cipher), reporter);
        mm.mark_group_report_pending(100);
        let expired_at = Instant::now() - CIPHERING_ACK_TIMEOUT - Duration::from_secs(1);
        mm.pending_ciphering.get_mut(&100).unwrap().started = expired_at;
        mm.group_report_in_flight.insert(100, expired_at);

        mm.process_pending_ciphering();

        assert!(!mm.pending_ciphering.contains_key(&100));
        assert!(!mm.group_report_in_flight.contains_key(&100));
        assert!(
            mm.client_mgr.get_client_by_issi(100).and_then(|client| client.ciphering).is_none(),
            "an expired report must keep the previous ciphering state"
        );
        assert!(!mm.config.state_read().subscribers.encrypted(100).unwrap_or(false));
    }

    fn actions(queue: &mut MessageQueue) -> Vec<BrewSubscriberAction> {
        let mut result = Vec::new();
        while let Some(message) = queue.pop_front() {
            if let SapMsgInner::MmSubscriberUpdate(update) = message.msg {
                result.push(update.action);
            }
        }
        result
    }

    #[test]
    fn unanswered_check_drops_presence_once_and_preserves_identity_and_groups() {
        let (mut mm, events) = station();
        radio(&mut mm, 100);
        while events.try_recv().is_some() {}
        mm.client_mgr.set_pending_command(100, 0);
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert!(actions(&mut queue).contains(&BrewSubscriberAction::Deregister));
        assert!(matches!(events.try_recv(), Some(TelemetryEvent::MsTimeoutDrop { issi: 100 })));
        assert!(mm.client_mgr.get_client_by_issi(100).unwrap().groups.contains(&268));
        assert_eq!(mm.client_mgr.snapshot_for_recovery()[0].1, vec![268]);
        mm.client_mgr.set_pending_command(100, 0);
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(actions(&mut queue).is_empty());
        assert!(events.try_recv().is_none());
    }

    /// Simulation (field question 2026-11-18): an idle radio that misses one presence check.
    /// Step the clock second by second, let every probe go out over the air, record what
    /// reaches Brew, then let the radio answer a later probe with a demand location update.
    /// D-LOCATION UPDATE COMMANDs and Brew updates of a station whose config is the example
    /// file plus `presence`, for one registered radio that stays silent for `secs` seconds.
    fn sim_silent_radio(presence: Option<u32>, secs: u64) -> (Vec<u64>, usize) {
        let mut text = include_str!("../../../../example_config/config.toml").to_string();
        if let Some(v) = presence {
            text = text.replace("[cell_info]\n", &format!("[cell_info]\npresence_check_secs = {v}\n"));
            assert!(text.contains("\npresence_check_secs = "), "the example config has a [cell_info] section");
        }
        let cfg = tetra_config::bluestation::from_toml_str(&text).unwrap();
        let (sink, _events) = telemetry_channel();
        let mut mm = MmBs::new(SharedConfig::from_parts(cfg, None), Some(sink), None);
        mm.registration_checks_rf_ready = true;
        radio(&mut mm, 100);
        mm.config.state_write().subscribers.affiliate(100, 268);
        let start = Instant::now();
        mm.client_mgr.reset_registration_timer_at(100, start);
        mm.registration_check_last_tick = Some(start);
        let (mut probes, mut brew) = (Vec::new(), 0);
        for sec in 1..=secs {
            let now = start + Duration::from_secs(sec);
            let ts = TdmaTime { t: 1, f: ((sec % 18) + 1) as u8, m: ((sec / 18) % 60 + 1) as u8, h: 0 };
            let mut queue = MessageQueue::new();
            mm.drive_registration_checks(&mut queue, ts, now, true);
            for r in mm.registration_probe_receipts.values() {
                if !r.has_been_transmitted() {
                    r.mark_transmitted();
                }
            }
            while let Some(m) = queue.pop_front() {
                match m.msg {
                    SapMsgInner::LmmMleUnitdataReq(_) => probes.push(sec),
                    SapMsgInner::MmSubscriberUpdate(_) => brew += 1,
                    _ => {}
                }
            }
        }
        (probes, brew)
    }

    /// A station whose config does not set `presence_check_secs` runs no presence check: a
    /// silent radio is not commanded to register and stays registered (it is the periodic
    /// registration, 3600 s, that ends a registration). An explicit value still runs the check.
    #[test]
    fn sim_presence_check_is_off_unless_the_config_sets_it() {
        let (probes, brew) = sim_silent_radio(None, 1800);
        assert!(probes.is_empty(), "no D-LOCATION UPDATE COMMAND without presence_check_secs: {probes:?}");
        assert_eq!(brew, 0, "the silent radio stays registered at the Brew server");

        let (probes, brew) = sim_silent_radio(Some(0), 1800);
        assert!(probes.is_empty() && brew == 0, "0 is off too: {probes:?}");

        let (probes, brew) = sim_silent_radio(Some(30), 120);
        assert_eq!(probes.first(), Some(&30), "an explicit 30 checks after 30 s of silence: {probes:?}");
        assert!(brew > 0, "and drops the radio that does not answer");
    }

    #[test]
    fn sim_switched_off_radio_is_asked_for_ten_minutes_after_the_drop_and_then_left_alone() {
        let (mut mm, _events) = station();
        radio(&mut mm, 100);
        mm.config.state_write().subscribers.affiliate(100, 268);
        let start = Instant::now();
        mm.client_mgr.reset_registration_timer_at(100, start);
        mm.registration_check_last_tick = Some(start);
        let mut probes = Vec::new();
        let mut brew = Vec::new();
        let mut answered_at = None;
        let mut quiet = Vec::new();
        for sec in 1..=1000u64 {
            let now = start + Duration::from_secs(sec);
            let ts = TdmaTime { t: 1, f: ((sec % 18) + 1) as u8, m: ((sec / 18) % 60 + 1) as u8, h: 0 };
            let mut queue = MessageQueue::new();
            mm.drive_registration_checks(&mut queue, ts, now, true);
            for r in mm.registration_probe_receipts.values() {
                if !r.has_been_transmitted() {
                    r.mark_transmitted();
                    quiet.push((sec, r.loss_is_expected()));
                }
            }
            while let Some(m) = queue.pop_front() {
                match m.msg {
                    SapMsgInner::LmmMleUnitdataReq(_) => probes.push(sec),
                    SapMsgInner::MmSubscriberUpdate(u) => brew.push((sec, u.action, u.groups)),
                    _ => {}
                }
            }
            // The radio is switched off and stays silent; at 900 s it is switched on again and
            // registers by itself.
            if sec == 900 {
                let pdu = ULocationUpdateDemand {
                    location_update_type: LocationUpdateType::ItsiAttach,
                    request_to_append_la: false,
                    cipher_control: false,
                    ciphering_parameters: None,
                    class_of_ms: None,
                    energy_saving_mode: None,
                    la_information: None,
                    ssi: Some(100),
                    address_extension: None,
                    group_identity_location_demand: None,
                    group_report_response: None,
                    authentication_uplink: None,
                    extended_capabilities: None,
                    proprietary: None,
                };
                let mut sdu = BitBuffer::new_autoexpand(512);
                pdu.to_bitbuf(&mut sdu).unwrap();
                sdu.seek(0);
                let msg = SapMsg {
                    sap: Sap::LmmSap,
                    src: TetraEntity::Mle,
                    dest: TetraEntity::Mm,
                    msg: SapMsgInner::LmmMleUnitdataInd(tetra_saps::lmm::LmmMleUnitdataInd {
                        rx_ack: None,
                        encrypted: false,
                        sdu,
                        handle: 0,
                        received_address: TetraAddress::issi(100),
                    }),
                };
                let mut q = MessageQueue::new();
                mm.rx_u_location_update_demand(&mut q, msg);
                while let Some(m) = q.pop_front() {
                    if let SapMsgInner::MmSubscriberUpdate(u) = m.msg {
                        brew.push((sec, u.action, u.groups));
                    }
                }
                // The handler stamps the registration with the real clock; move it onto the
                // simulated one.
                mm.client_mgr.reset_registration_timer_at(100, now);
                answered_at = Some(sec);
            }
        }
        eprintln!("probes at {:?}", probes);
        eprintln!("brew: {:?}", brew);
        eprintln!("answered at {:?}", answered_at);
        let dropped = brew.iter().find(|(_, a, _)| *a == BrewSubscriberAction::Deregister).map(|(s, _, _)| *s);
        assert!(dropped.is_some(), "a missed check deregisters the radio at Brew");
        let dropped = dropped.unwrap();
        // For ten minutes after the drop the radio is still asked, without a warning for the
        // missing answer; the check that led to the drop does warn.
        let retries: Vec<u64> = probes.iter().copied().filter(|p| *p > dropped && *p < 900).collect();
        assert!(retries.len() >= 5, "a dropped radio is still asked for a while, got {:?}", retries);
        assert!(
            retries.iter().all(|p| *p <= dropped + 600 + 1),
            "no checks later than ten minutes after the drop at {}, got {:?}",
            dropped,
            retries
        );
        assert!(quiet.iter().all(|(sec, q)| *q == (*sec > dropped && *sec < 900)), "only the retries are quiet: {:?}", quiet);
        let back = answered_at.expect("the radio registered again");
        assert!(brew.iter().any(|(s, a, _)| *s == back && *a == BrewSubscriberAction::Register));
        // Once it is back it is checked again as usual.
        assert!(probes.iter().any(|p| *p > back), "a radio back on the cell is checked again");
    }

    #[test]
    fn sim_missed_presence_check_drops_the_radio_at_brew_until_it_answers_again() {
        let (mut mm, _events) = station();
        radio(&mut mm, 100);
        mm.config.state_write().subscribers.affiliate(100, 268);
        let start = Instant::now();
        mm.client_mgr.reset_registration_timer_at(100, start);
        mm.registration_check_last_tick = Some(start);
        let mut probes = Vec::new();
        let mut brew = Vec::new();
        let mut answered_at = None;
        for sec in 1..=240u64 {
            let now = start + Duration::from_secs(sec);
            let ts = TdmaTime { t: 1, f: ((sec % 18) + 1) as u8, m: ((sec / 18) % 60 + 1) as u8, h: 0 };
            let mut queue = MessageQueue::new();
            mm.drive_registration_checks(&mut queue, ts, now, true);
            for r in mm.registration_probe_receipts.values() {
                if !r.has_been_transmitted() {
                    r.mark_transmitted();
                }
            }
            while let Some(m) = queue.pop_front() {
                match m.msg {
                    SapMsgInner::LmmMleUnitdataReq(_) => probes.push(sec),
                    SapMsgInner::MmSubscriberUpdate(u) => brew.push((sec, u.action, u.groups)),
                    _ => {}
                }
            }
            // The radio stays quiet until the first probe after it was dropped, then answers it.
            if answered_at.is_none() && !brew.is_empty() && probes.last().is_some_and(|p| *p == sec) {
                let pdu = ULocationUpdateDemand {
                    location_update_type: LocationUpdateType::DemandLocationUpdating,
                    request_to_append_la: false,
                    cipher_control: false,
                    ciphering_parameters: None,
                    class_of_ms: None,
                    energy_saving_mode: None,
                    la_information: None,
                    ssi: Some(100),
                    address_extension: None,
                    group_identity_location_demand: None,
                    group_report_response: None,
                    authentication_uplink: None,
                    extended_capabilities: None,
                    proprietary: None,
                };
                let mut sdu = BitBuffer::new_autoexpand(512);
                pdu.to_bitbuf(&mut sdu).unwrap();
                sdu.seek(0);
                let msg = SapMsg {
                    sap: Sap::LmmSap,
                    src: TetraEntity::Mle,
                    dest: TetraEntity::Mm,
                    msg: SapMsgInner::LmmMleUnitdataInd(tetra_saps::lmm::LmmMleUnitdataInd {
                        rx_ack: None,
                        encrypted: false,
                        sdu,
                        handle: 0,
                        received_address: TetraAddress::issi(100),
                    }),
                };
                let mut q = MessageQueue::new();
                mm.rx_u_location_update_demand(&mut q, msg);
                while let Some(m) = q.pop_front() {
                    if let SapMsgInner::MmSubscriberUpdate(u) = m.msg {
                        brew.push((sec, u.action, u.groups));
                    }
                }
                // The handler stamps the registration with the real clock; move it onto the
                // simulated one.
                mm.client_mgr.reset_registration_timer_at(100, now);
                answered_at = Some(sec);
            }
        }
        eprintln!("probes at {:?}", probes);
        eprintln!("brew: {:?}", brew);
        eprintln!("answered at {:?}", answered_at);
        let dropped = brew.iter().find(|(_, a, _)| *a == BrewSubscriberAction::Deregister).map(|(s, _, _)| *s);
        assert!(dropped.is_some(), "a missed check deregisters the radio at Brew");
        let back = answered_at.expect("a dropped radio is probed again");
        assert!(brew.iter().any(|(s, a, _)| *s == back && *a == BrewSubscriberAction::Register));
        assert!(brew.iter().any(|(s, a, g)| *s >= back && *a == BrewSubscriberAction::Affiliate && g.contains(&268)));
    }

    #[test]
    fn decoded_uplink_after_probe_keeps_a_quiet_registered_radio_online() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        mm.client_mgr.set_pending_command(100, 0);
        mm.client_mgr.update_client_rssi(100, -45.0);
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        assert!(!mm.client_mgr.is_pending_command(100));
        assert!(actions(&mut queue).is_empty());
    }

    #[test]
    fn group_listeners_and_ringing_private_participants_are_not_dropped() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        radio(&mut mm, 101);
        mm.config.state_write().active_call_ts.insert(268, (1521, 2, 1));
        mm.client_mgr.set_pending_command(100, 0);
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        mm.config.state_write().active_call_ts.clear();
        mm.config.state_write().registration_probe_busy_issis.insert(101);
        mm.client_mgr.set_pending_command(101, 0);
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(mm.config.state_read().subscribers.is_registered(101));
        assert!(actions(&mut queue).is_empty());
    }

    #[test]
    fn unavailable_rf_and_local_stalls_restart_checks_without_offline_events() {
        let (mut mm, events) = station();
        radio(&mut mm, 100);
        while events.try_recv().is_some() {}
        mm.client_mgr.set_pending_command(100, 0);
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), false);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(!mm.client_mgr.is_pending_command(100));
        mm.client_mgr.set_pending_command(100, 0);
        mm.registration_check_last_tick = Some(Instant::now() - Duration::from_secs(20));
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        assert!(!mm.client_mgr.is_pending_command(100));
        assert!(events.try_recv().is_none());
        assert!(actions(&mut queue).is_empty());
    }

    #[test]
    fn explicit_registration_cleanup_discards_old_pending_ciphering() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let reporter = TxReporter::new();
        mm.replace_pending_ciphering(100, Some(CipheringParameters::class2(2, 3)), reporter.clone());
        mm.mark_group_report_pending(100);
        mm.group_report_requested_at.insert(100, Instant::now());
        mm.otar_pending.insert(100, PendingOtar { sckn: 24, sck_vn: 2, started: Instant::now() });
        assert!(mm.pending_ciphering.contains_key(&100));
        assert!(mm.group_report_in_flight.contains_key(&100));

        // The outbound PDU was transmitted before the registration ended.
        // Simulate its delayed LLC ACK arriving only after cleanup.
        reporter.mark_transmitted();
        mm.clear_registration_transients(100);
        assert!(!mm.pending_ciphering.contains_key(&100));
        assert!(!mm.group_report_in_flight.contains_key(&100));
        assert!(!mm.group_report_requested_at.contains_key(&100));
        assert!(!mm.otar_pending.contains_key(&100));
        reporter.mark_acknowledged();
        mm.process_pending_ciphering();
        assert!(mm.client_mgr.get_client_by_issi(100).and_then(|c| c.ciphering).is_none());
    }

    #[test]
    fn group_report_response_zero_means_complete_and_one_is_reserved() {
        assert!(super::group_report_response_is_complete(1, 0_u128));
        assert!(!super::group_report_response_is_complete(1, 1_u128));
        // The complete marker is exactly one bit. Reject truncated or extra bits.
        assert!(!super::group_report_response_is_complete(0, 0_u128));
        assert!(!super::group_report_response_is_complete(2, 0_u128));
        assert!(!super::group_report_response_is_complete(2, 2_u128));
    }

    #[test]
    fn otar_result_requires_pending_sck_and_matching_number() {
        use tetra_pdus::mm::pdus::otar_sck::SckNumberAndResult;
        let (mut mm, _) = station();
        let make_result = |sckn: u8| UOtarSckResult {
            results: vec![SckNumberAndResult {
                sckn,
                result: ProvisionResult::Accepted,
                current_sck_vn: None,
            }],
            address_extension: None,
            proprietary: None,
        };
        // An unsolicited success cannot be reported as successful provision.
        mm.rx_u_otar_sck_result(100, make_result(23));
        assert!(!mm.otar_pending.contains_key(&100));

        mm.otar_pending.insert(100, PendingOtar {
            sckn: 24,
            sck_vn: 2,
            started: Instant::now(),
        });
        // SCK 23 must not consume a pending provision of SCK 24.
        mm.rx_u_otar_sck_result(100, make_result(23));
        assert!(mm.otar_pending.contains_key(&100));
        mm.rx_u_otar_sck_result(100, make_result(24));
        assert!(!mm.otar_pending.contains_key(&100));
    }

    #[test]
    fn group_attach_filter_uses_pending_negotiated_ciphering_mode() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);

        assert!(!mm.effective_group_attach_encrypted(100));

        let cipher = CipheringParameters::class2(2, 3);
        mm.pending_ciphering.insert(
            100,
            PendingCiphering {
                dck: None,
                ciphering: Some(cipher),
                reporter: TxReporter::new(),
                awaiting_group_report: true,
                started: Instant::now(),
            },
        );
        assert!(mm.effective_group_attach_encrypted(100),
            "a pending encrypted registration must admit groups of the negotiated encrypted mode");

        mm.pending_ciphering.get_mut(&100).unwrap().ciphering = None;
        assert!(!mm.effective_group_attach_encrypted(100),
            "a pending clear-mode transition must use clear group eligibility");

        mm.config.state_write().subscribers.set_encrypted(100, true);
        mm.pending_ciphering.remove(&100);
        assert!(mm.effective_group_attach_encrypted(100),
            "without a pending transition, group eligibility must use committed subscriber state");
    }

    /// Regression: an unregistered/returning SC2 radio may send an encrypted
    /// random access. A clear-mode D-LOCATION-UPDATE-COMMAND used to switch the
    /// Motorola back to clear on re-attach, while the subsequent registration
    /// and CMCE downlink were negotiated as encrypted.
    #[test]
    fn class2_registration_command_advertises_ksg_and_sckn() {
        let (mut mm, _) = station();
        let mut cfg = (*mm.config.config()).clone();
        cfg.security.aie = Some(tetra_config::bluestation::CfgAie {
            class3: None,
	    enabled: true,
            ksg: 2,
            sckn: 24,
            sck_vn: 2,
            sck: tetra_config::bluestation::CipherKey([0; 10]),
            clear_groups: Vec::new(),
        });
        mm.config = SharedConfig::from_parts(cfg, None);

        let mut queue = MessageQueue::new();
        mm.send_d_location_update_command(&mut queue, 200, 0);
        let SapMsgInner::LmmMleUnitdataReq(mut request) = queue.pop_front().unwrap().msg else {
            panic!("expected D-LOCATION-UPDATE-COMMAND")
        };
        assert_eq!(
            request.sdu.read_field(4, "pdu_type").unwrap(),
            tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw()
        );
        assert_eq!(request.sdu.read_field(1, "group_report").unwrap(), 1);
        assert_eq!(request.sdu.read_field(1, "cipher_control").unwrap(), 1);
        assert_eq!(request.sdu.read_field(10, "ciphering_parameters").unwrap(),
            CipheringParameters::class2(2, 24).to_bits());
        assert!(!request.encryption_flag, "initial location command must still be clear");
    }

    #[test]
    fn live_location_area_change_asks_every_registered_radio_to_register_again() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        radio(&mut mm, 101);
        let mut queue = MessageQueue::new();
        let lu_commands = |queue: &mut MessageQueue| {
            let mut issis = Vec::new();
            while let Some(m) = queue.pop_front() {
                if let SapMsgInner::LmmMleUnitdataReq(mut r) = m.msg
                    && r.sdu.read_field(4, "pdu_type").unwrap()
                        == tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw()
                {
                    issis.push(r.address.ssi);
                }
            }
            issis
        };
        let ts = TdmaTime::default();
        mm.follow_location_area(&mut queue, ts);
        assert!(lu_commands(&mut queue).is_empty(), "no reload, no command");

        // A reload that changes something else: nobody is asked.
        let mut other = (*mm.config.config()).clone();
        other.cell.presence_check_secs += 1;
        mm.config.replace_config(other).unwrap();
        mm.follow_location_area(&mut queue, ts);
        assert!(lu_commands(&mut queue).is_empty());

        let mut moved = (*mm.config.config()).clone();
        moved.cell.location_area = (moved.cell.location_area + 1) & 0x3FFF;
        mm.config.replace_config(moved).unwrap();
        mm.follow_location_area(&mut queue, ts);
        mm.follow_location_area(&mut queue, ts);
        let mut asked = lu_commands(&mut queue);
        assert_eq!(asked.len(), 1, "one radio per frame");
        mm.follow_location_area(&mut queue, ts.add_timeslots(4));
        asked.extend(lu_commands(&mut queue));
        mm.follow_location_area(&mut queue, ts.add_timeslots(8));
        asked.extend(lu_commands(&mut queue));
        asked.sort();
        assert_eq!(asked, vec![100, 101], "every registered radio is asked once");
    }

    #[test]
    fn a_new_cell_identity_deregisters_every_radio_instead_of_commanding_it() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        radio(&mut mm, 101);
        let mut queue = MessageQueue::new();
        let mut moved = (*mm.config.config()).clone();
        moved.cell.colour_code = (moved.cell.colour_code + 1) % 64;
        moved.cell.location_area = (moved.cell.location_area + 1) & 0x3FFF;
        mm.config.replace_config(moved).unwrap();
        mm.follow_location_area(&mut queue, TdmaTime::default());
        let mut deregistered = Vec::new();
        let mut commands = 0;
        while let Some(m) = queue.pop_front() {
            match m.msg {
                SapMsgInner::MmSubscriberUpdate(u) if u.action == BrewSubscriberAction::Deregister && m.dest == TetraEntity::Cmce => deregistered.push(u.issi),
                SapMsgInner::LmmMleUnitdataReq(_) => commands += 1,
                _ => {}
            }
        }
        deregistered.sort();
        assert_eq!(deregistered, vec![100, 101]);
        assert_eq!(commands, 0, "radios lost the cell: nothing to command");
        assert!(mm.client_mgr.all_known_issis().is_empty());
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        mm.follow_location_area(&mut queue, TdmaTime::default().add_timeslots(4));
        assert!(queue.pop_front().is_none(), "once");
    }

    fn class2(key: u8) -> tetra_config::bluestation::CfgAie {
        tetra_config::bluestation::CfgAie {
            class3: None,
            enabled: true,
            ksg: 1,
            sckn: 4,
            sck: tetra_config::bluestation::CipherKey([key; 10]),
            sck_vn: u16::from(key),
            clear_groups: Vec::new(),
        }
    }

    fn ck_change_demands(queue: &mut MessageQueue) -> Vec<(u32, DCkChangeDemand)> {
        let mut out = Vec::new();
        while let Some(m) = queue.pop_front() {
            if let SapMsgInner::LmmMleUnitdataReq(mut req) = m.msg
                && let Ok(d) = DCkChangeDemand::from_bitbuf(&mut req.sdu)
            {
                out.push((req.address.ssi, d));
            }
        }
        out
    }

    /// A security change saved at run time: every registered radio, clear ones too, is told the
    /// slot with D-CK CHANGE DEMAND (EN 300 392-7 clauses 4.5.5.6, 4.5.6.0, 4.5.6.2), at least the
    /// lead time ahead and on a multiframe start; the config follows a few slots after that slot.
    #[test]
    fn a_saved_class_change_is_announced_to_every_radio_and_committed_after_its_slot() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        radio(&mut mm, 101);
        mm.config.state_write().air_change = Some(tetra_config::bluestation::AirChange { target: Some(class2(9)), lead_secs: 5, at: None });
        let ts = TdmaTime { t: 2, f: 3, m: 10, h: 7 };
        let mut queue = MessageQueue::new();
        mm.follow_air_change(&mut queue, ts);
        let demands = ck_change_demands(&mut queue);
        assert_eq!(demands.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![100, 101]);
        let d = &demands[0].1;
        assert_eq!(d.change_of_class, 0b10, "transition to security class 2");
        assert_eq!(d.key, KeyChange::Sck(vec![(4, 9)]));
        let at = mm.config.state_read().air_change.as_ref().unwrap().at.expect("announced");
        assert_eq!(d.time, ChangeTime::AbsoluteIv { t: at.t, f: at.f, m: at.m, h: at.h });
        assert_eq!((at.t, at.f), (1, 1), "first slot of a multiframe");
        assert!(at.diff(ts) >= 5 * 18 * 1000 / 255, "at least the lead time ahead");

        mm.follow_air_change(&mut queue, at.add_timeslots(AIR_CHANGE_COMMIT_SLOTS - 1));
        assert!(queue.pop_front().is_none(), "announced once");
        assert!(mm.config.config().security.aie.is_none(), "not committed before its slot has passed");
        mm.follow_air_change(&mut queue, at.add_timeslots(AIR_CHANGE_COMMIT_SLOTS));
        assert_eq!(mm.config.config().security.aie.as_ref().map(|a| a.sck_vn), Some(9));
        assert!(mm.config.state_read().air_change.is_none());
    }

    #[test]
    fn radio_change_preserves_a_live_fleet_revocation() {
        let (mut mm, _) = station();
        let mut cfg = (*mm.config.config()).clone();
        cfg.control = Some(tetra_config::bluestation::CfgControl {
            host: "test.example".into(),
            port: 443,
            use_tls: true,
            ca_cert: None,
            credentials: None,
            automatic: false,
            fleet_control: true,
        });
        mm.config.replace_config(cfg).unwrap();
        mm.config.state_write().fleet_control.enabled = false;
        mm.commit_air_change(Some(class2(9)), None, Some(2));
        assert!(!mm.config.state_read().fleet_control.enabled);
        assert!(!mm.config.config().control.as_ref().unwrap().fleet_control);
    }

    #[test]
    fn back_to_class_1_names_no_key_and_keeps_encrypted_radios_registered_in_clear() {
        let (mut mm, _) = station();
        let mut cfg = (*mm.config.config()).clone();
        cfg.security.aie = Some(class2(3));
        mm.config.replace_config(cfg).unwrap();
        radio(&mut mm, 100);
        mm.registration_encryption.insert(100, true);
        mm.config.state_write().subscribers.set_encrypted(100, true);
        mm.config.state_write().air_change = Some(tetra_config::bluestation::AirChange { target: None, lead_secs: 5, at: None });
        let mut queue = MessageQueue::new();
        let ts = TdmaTime { t: 1, f: 1, m: 1, h: 0 };
        mm.follow_air_change(&mut queue, ts);
        let demands = ck_change_demands(&mut queue);
        assert_eq!(demands.len(), 1);
        assert_eq!((demands[0].1.change_of_class, demands[0].1.key.clone()), (0b01, KeyChange::NoCipherKey));
        let at = mm.config.state_read().air_change.as_ref().unwrap().at.unwrap();
        mm.follow_air_change(&mut queue, at.add_timeslots(AIR_CHANGE_COMMIT_SLOTS));
        assert!(crate::aie::effective(&mm.config.config()).is_none());
        assert_eq!(mm.registration_encryption.get(&100), Some(&false));
        assert_eq!(mm.config.state_read().subscribers.encrypted(100), Some(false));
        assert!(mm.client_mgr.client_is_known(100), "stays registered (clause 4.5.6.0)");
    }

    #[test]
    fn a_retired_cell_drops_its_registrations_only_when_no_other_cell_serves_its_area() {
        let deregistered = |mm: &mut MmBs| {
            let mut queue = MessageQueue::new();
            mm.follow_location_area(&mut queue, TdmaTime::default());
            let mut issis = Vec::new();
            while let Some(m) = queue.pop_front() {
                match m.msg {
                    SapMsgInner::MmSubscriberUpdate(u) if u.action == BrewSubscriberAction::Deregister => issis.push(u.issi),
                    SapMsgInner::LmmMleUnitdataReq(_) => panic!("nothing goes on air for a cell that leaves"),
                    _ => {}
                }
            }
            issis.sort();
            issis
        };
        let (mut kept, _) = station();
        radio(&mut kept, 100);
        kept.config.retire(tetra_config::bluestation::Retirement::KeepRegistrations);
        assert!(deregistered(&mut kept).is_empty(), "radios reselect within the location area");

        let (mut dropped, _) = station();
        radio(&mut dropped, 100);
        radio(&mut dropped, 101);
        dropped.config.retire(tetra_config::bluestation::Retirement::DropRegistrations);
        assert_eq!(deregistered(&mut dropped), vec![100, 101]);
        assert!(dropped.client_mgr.all_known_issis().is_empty());
    }

    #[test]
    fn class1_registration_command_remains_clear() {
        let (mut mm, _) = station();
        let mut cfg = (*mm.config.config()).clone();
        cfg.security.aie = None;
        mm.config = SharedConfig::from_parts(cfg, None);
        let mut queue = MessageQueue::new();
        mm.send_d_location_update_command(&mut queue, 200, 0);
        let SapMsgInner::LmmMleUnitdataReq(mut request) = queue.pop_front().unwrap().msg else {
            panic!("expected D-LOCATION-UPDATE-COMMAND")
        };
        assert_eq!(request.sdu.read_field(4, "pdu_type").unwrap(),
            tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw());
        assert_eq!(request.sdu.read_field(1, "group_report").unwrap(), 1);
        assert_eq!(request.sdu.read_field(1, "cipher_control").unwrap(), 0);
        assert_eq!(request.sdu.read_field(1, "obit").unwrap(), 0);
        assert!(!request.encryption_flag);
    }

    #[test]
    fn presence_probe_preserves_group_attachment_and_ciphering_parameters() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let cipher = tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters::class2(2, 3);
        mm.client_mgr.set_client_ciphering(100, Some(cipher)).unwrap();
        let mut queue = MessageQueue::new();
        let _ = mm.send_registration_check(&mut queue, 100, true);
        let message = queue.pop_front().unwrap();
        let SapMsgInner::LmmMleUnitdataReq(mut request) = message.msg else {
            panic!("presence command missing")
        };
        assert_eq!(
            request.sdu.read_field(4, "pdu_type").unwrap(),
            tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw()
        );
        assert_eq!(request.sdu.read_field(1, "group_report").unwrap(), 0);
        assert_eq!(request.sdu.read_field(1, "cipher_control").unwrap(), 1);
        assert_eq!(request.sdu.read_field(10, "ciphering_parameters").unwrap(), cipher.to_bits());
        assert!(mm.client_mgr.get_client_by_issi(100).unwrap().groups.contains(&268));
    }

    #[test]
    fn new_presence_probes_are_limited_to_one_per_tdma_frame() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        radio(&mut mm, 101);
        let now = Instant::now() + Duration::from_secs(31);
        mm.registration_check_last_tick = Some(now - Duration::from_secs(1));
        let ts = TdmaTime { t: 1, f: 1, m: 1, h: 0 };
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, ts, now, true);
        assert!(queue.pop_front().is_some());
        assert!(queue.pop_front().is_none());
        mm.drive_registration_checks(&mut queue, ts, now, true);
        assert!(queue.pop_front().is_none());
        let next = TdmaTime { t: 1, f: 2, m: 1, h: 0 };
        mm.drive_registration_checks(&mut queue, next, now, true);
        assert!(queue.pop_front().is_some());
        assert!(queue.pop_front().is_none());
    }

    fn probes(queue: &mut MessageQueue) -> Vec<u32> {
        std::iter::from_fn(|| queue.pop_front())
            .filter_map(|m| match m.msg {
                SapMsgInner::CmceCallControl(CallControl::SitePresenceProbe { issi }) if m.dest == TetraEntity::Brew => Some(issi),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_site_linked_cell_has_its_location_area_siblings_check_presence_too() {
        let now = Instant::now() + Duration::from_secs(31);
        let ts = TdmaTime { t: 1, f: 1, m: 1, h: 0 };
        for linked in [false, true] {
            let (mut mm, _) = station_linked(linked);
            radio(&mut mm, 100);
            mm.registration_check_last_tick = Some(now - Duration::from_secs(1));
            let mut queue = MessageQueue::new();
            mm.drive_registration_checks(&mut queue, ts, now, true);
            let expected: Vec<u32> = if linked { vec![100] } else { vec![] };
            assert_eq!(probes(&mut queue), expected, "linked = {linked}");
        }
    }

    #[test]
    fn unsent_or_discarded_local_probe_retries_without_marking_a_radio_offline() {
        for discarded in [false, true] {
            let (mut mm, events) = station();
            radio(&mut mm, 100);
            while events.try_recv().is_some() {}
            let mut queue = MessageQueue::new();
            let receipt = mm.send_registration_check(&mut queue, 100, true).unwrap();
            let queued_at = Instant::now();
            mm.client_mgr.queue_registration_command(100, queued_at);
            mm.registration_probe_receipts.insert(100, receipt.clone());
            if discarded {
                receipt.mark_discarded();
            }
            mm.drive_registration_checks(&mut queue, TdmaTime::default(), queued_at, true);
            assert!(mm.client_mgr.get_client_by_issi(100).unwrap().grace_expires_at.is_none());
            assert!(mm.client_mgr.is_pending_command(100));
            let stale_at = queued_at + Duration::from_secs(16);
            mm.registration_check_last_tick = Some(stale_at - Duration::from_secs(1));
            mm.drive_registration_checks(&mut queue, TdmaTime::default(), stale_at, true);
            assert!(!mm.client_mgr.is_pending_command(100));
            assert!(mm.registration_probe_receipts.is_empty());
            assert!(mm.config.state_read().subscribers.is_registered(100));
            assert!(events.try_recv().is_none());
            let retry_at = stale_at + Duration::from_secs(31);
            mm.registration_check_last_tick = Some(retry_at - Duration::from_secs(1));
            let _ = actions(&mut queue);
            mm.drive_registration_checks(&mut queue, TdmaTime::default(), retry_at, true);
            assert!(mm.client_mgr.is_pending_command(100));
            assert_eq!(mm.registration_probe_receipts.len(), 1);
            assert!(queue.pop_front().is_some());
            assert!(mm.config.state_read().subscribers.is_registered(100));
        }
    }

    #[test]
    fn one_minute_profile_preserves_registration_until_a_transmitted_probe_gets_full_grace() {
        let (mut mm, events) = station();
        radio(&mut mm, 100);
        while events.try_recv().is_some() {}
        // The fixture uses a longer grace for separate ACK tests. Set the shipped profile.
        let mut config = (*mm.config.config()).clone();
        config.cell.presence_response_secs = 30;
        mm.config = SharedConfig::from_parts(config, None);
        mm.config.state_write().subscribers.register(100);
        let probe_at = Instant::now() + Duration::from_secs(31);
        mm.registration_check_last_tick = Some(probe_at - Duration::from_secs(1));
        let mut queue = MessageQueue::new();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), probe_at, true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        let receipt = mm.registration_probe_receipts[&100].clone();
        receipt.mark_transmitted();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), probe_at, true);
        let before = probe_at + Duration::from_secs(29);
        mm.registration_check_last_tick = Some(before - Duration::from_secs(1));
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), before, true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        let expires = probe_at + Duration::from_secs(30);
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), expires, true);
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert!(matches!(events.try_recv(), Some(TelemetryEvent::MsTimeoutDrop { issi: 100 })));
        assert!(actions(&mut queue).contains(&BrewSubscriberAction::Deregister));
    }

    #[test]
    fn returning_known_radio_is_prompted_to_register_without_trusting_rssi_as_registration() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        mm.config.state_write().subscribers.deregister(100);
        let cipher = tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters::class2(2, 3);
        mm.client_mgr.set_client_ciphering(100, Some(cipher)).unwrap();
        mm.client_mgr.update_client_rssi(100, -45.0);
        let mut queue = MessageQueue::new();
        mm.maybe_reactive_recovery(&mut queue, 100);
        let message = queue.pop_front().expect("returning radio needs an immediate location update request");
        let SapMsgInner::LmmMleUnitdataReq(mut request) = message.msg else {
            panic!("unexpected coverage-return message")
        };
        assert_eq!(
            request.sdu.read_field(4, "pdu_type").unwrap(),
            tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw()
        );
        assert_eq!(request.sdu.read_field(1, "group_report").unwrap(), 0);
        assert_eq!(request.sdu.read_field(1, "cipher_control").unwrap(), 1);
        assert_eq!(request.sdu.read_field(10, "ciphering_parameters").unwrap(), cipher.to_bits());
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert!(mm.client_mgr.get_client_by_issi(100).unwrap().groups.contains(&268));
        mm.maybe_reactive_recovery(&mut queue, 100);
        assert!(queue.pop_front().is_none(), "a burst of returning PTT samples must not flood MCCH");
    }

    fn group_update_ind(issi: u32, sdu: BitBuffer) -> SapMsg {
        SapMsg {
            sap: Sap::LmmSap,
            src: TetraEntity::Mle,
            dest: TetraEntity::Mm,
            msg: SapMsgInner::LmmMleUnitdataInd(tetra_saps::lmm::LmmMleUnitdataInd {
                rx_ack: None,
                encrypted: false,
                sdu,
                handle: 0,
                received_address: TetraAddress::issi(issi),
            }),
        }
    }

    /// The radio selects `gssi`: the MAC sees the burst first (RSSI sample), then the PDU reaches MM.
    fn radio_selects_group(mm: &mut MmBs, queue: &mut MessageQueue, issi: u32, gssi: u32) {
        let pdu = UAttachDetachGroupIdentity {
            group_identity_report: false,
            group_identity_attach_detach_mode: true,
            group_report_response: None,
            group_identity_uplink: Some(vec![tetra_pdus::mm::fields::group_identity_uplink::GroupIdentityUplink {
                class_of_usage: Some(4),
                group_identity_detachment_uplink: None,
                gssi: Some(gssi),
                address_extension: None,
                vgssi: None,
            }]),
            proprietary: None,
        };
        let mut sdu = BitBuffer::new_autoexpand(128);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        mm.client_mgr.update_client_rssi(issi, -60.0);
        mm.maybe_reactive_recovery(queue, issi);
        mm.rx_u_attach_detach_group_identity(queue, group_update_ind(issi, sdu));
    }

    /// The radio registers on the command, with or without its groups in the registration.
    fn radio_answers_command(mm: &mut MmBs, queue: &mut MessageQueue, issi: u32, groups: Option<&[u32]>) {
        use tetra_pdus::mm::fields::group_identity_location_demand::GroupIdentityLocationDemand;
        use tetra_pdus::mm::fields::group_identity_uplink::GroupIdentityUplink;
        let pdu = ULocationUpdateDemand {
            location_update_type: LocationUpdateType::DemandLocationUpdating,
            request_to_append_la: false,
            cipher_control: false,
            ciphering_parameters: None,
            class_of_ms: None,
            energy_saving_mode: None,
            la_information: None,
            ssi: Some(issi as u64),
            address_extension: None,
            group_identity_location_demand: groups.map(|groups| GroupIdentityLocationDemand {
                group_identity_attach_detach_mode: 1,
                group_identity_uplink: Some(
                    groups
                        .iter()
                        .map(|&gssi| GroupIdentityUplink {
                            class_of_usage: Some(4),
                            group_identity_detachment_uplink: None,
                            gssi: Some(gssi),
                            address_extension: None,
                            vgssi: None,
                        })
                        .collect(),
                ),
            }),
            group_report_response: None,
            authentication_uplink: None,
            extended_capabilities: None,
            proprietary: None,
        };
        let mut sdu = BitBuffer::new_autoexpand(512);
        pdu.to_bitbuf(&mut sdu).unwrap();
        sdu.seek(0);
        mm.rx_u_location_update_demand(queue, group_update_ind(issi, sdu));
    }

    /// What MM sent, in the queue's order.
    #[derive(Debug, Default, PartialEq)]
    struct Sent {
        /// Group report bit of every D-LOCATION UPDATE COMMAND.
        commands: Vec<u64>,
        /// D-ATTACH/DETACH GROUP IDENTITY ACKNOWLEDGEMENTs.
        acks: usize,
        /// D-LOCATION UPDATE ACCEPTs.
        accepts: usize,
        /// D-ATTACH/DETACH GROUP IDENTITY with the group report request set (clause 16.8.3).
        report_requests: usize,
    }

    fn sent(queue: &mut MessageQueue) -> Sent {
        use tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl;
        let mut sent = Sent::default();
        while let Some(message) = queue.pop_front() {
            let SapMsgInner::LmmMleUnitdataReq(mut request) = message.msg else { continue };
            let pdu_type = request.sdu.read_field(4, "pdu_type").unwrap();
            if pdu_type == MmPduTypeDl::DLocationUpdateCommand.into_raw() {
                sent.commands.push(request.sdu.read_field(1, "group_report").unwrap());
            } else if pdu_type == MmPduTypeDl::DAttachDetachGroupIdentityAcknowledgement.into_raw() {
                sent.acks += 1;
            } else if pdu_type == MmPduTypeDl::DLocationUpdateAccept.into_raw() {
                sent.accepts += 1;
            } else if pdu_type == MmPduTypeDl::DAttachDetachGroupIdentity.into_raw() {
                assert_eq!(request.sdu.read_field(1, "group_identity_report").unwrap(), 1);
                sent.report_requests += 1;
            }
        }
        sent
    }

    fn groups_of(mm: &mut MmBs, issi: u32) -> Vec<u32> {
        let mut groups: Vec<u32> = mm.client_mgr.get_client_by_issi(issi).unwrap().groups.iter().copied().collect();
        groups.sort();
        groups
    }

    /// A radio the presence check dropped: MM keeps the client and its groups.
    fn dropped_radio(mm: &mut MmBs, issi: u32) {
        radio(mm, issi);
        mm.config.state_write().subscribers.deregister(issi);
    }

    #[test]
    fn group_change_of_a_dropped_radio_gets_one_plain_command_and_no_empty_ack() {
        let (mut mm, _) = station();
        dropped_radio(&mut mm, 100);
        let mut queue = MessageQueue::new();

        radio_selects_group(&mut mm, &mut queue, 100, 300);
        let first = sent(&mut queue);
        assert_eq!(first.acks, 0, "an acknowledgement without a group list means 'all accepted' (annex G rule 8)");
        assert_eq!(first.commands, vec![0], "one command to register (clause 16.4.3), the groups are fetched after it");
        assert_eq!(first.report_requests, 0);
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert_eq!(groups_of(&mut mm, 100), vec![268], "the unprocessed request must not change the groups");

        // The radio repeats the attach before it has acted on the command: nothing more.
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        assert_eq!(sent(&mut queue), Sent::default());
    }

    #[test]
    fn owed_group_change_is_fetched_with_a_group_report_request_after_the_registration() {
        let (mut mm, _) = station();
        dropped_radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        sent(&mut queue);

        // The radio registers without its groups: the station asks for them (clause 16.8.3).
        radio_answers_command(&mut mm, &mut queue, 100, None);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        let after_registration = sent(&mut queue);
        assert_eq!(after_registration.accepts, 1);
        assert_eq!(after_registration.report_requests, 1);
        assert_eq!(after_registration.commands, Vec::<u64>::new());

        // The report: detach all, attach the selected group.
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        let after_report = sent(&mut queue);
        assert_eq!((after_report.acks, after_report.report_requests), (1, 0));
        assert_eq!(groups_of(&mut mm, 100), vec![300]);
        assert_eq!(mm.config.state_read().subscribers.attached_groups_of(100), vec![300]);

        // Fetched once: the next registration is a plain one again.
        radio_answers_command(&mut mm, &mut queue, 100, None);
        assert_eq!(sent(&mut queue).report_requests, 0);
    }

    #[test]
    fn owed_group_change_needs_no_report_request_when_the_registration_carries_the_groups() {
        let (mut mm, _) = station();
        dropped_radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        sent(&mut queue);

        radio_answers_command(&mut mm, &mut queue, 100, Some(&[300]));
        let after_registration = sent(&mut queue);
        assert_eq!((after_registration.accepts, after_registration.report_requests), (1, 0));
        assert_eq!(groups_of(&mut mm, 100), vec![300]);

        radio_answers_command(&mut mm, &mut queue, 100, None);
        assert_eq!(sent(&mut queue).report_requests, 0, "nothing is owed any more");
    }

    #[test]
    fn stun_marks_the_radio_and_sends_d_disable_only_to_one_that_is_here() {
        let (mut mm, _) = station();
        let pdus = |queue: &mut MessageQueue| {
            let mut n = 0;
            while let Some(m) = queue.pop_front() {
                if matches!(m.msg, SapMsgInner::LmmMleUnitdataReq(_)) {
                    n += 1;
                }
            }
            n
        };
        let mut queue = MessageQueue::new();
        mm.do_ms_disable(&mut queue, 900, true);
        assert!(mm.config.state_read().disabled_issis.contains(&900));
        assert_eq!(pdus(&mut queue), 0);

        dropped_radio(&mut mm, 100);
        mm.do_ms_disable(&mut queue, 100, true);
        assert_eq!(pdus(&mut queue), 1);
        mm.do_ms_disable(&mut queue, 100, false);
        assert_eq!(pdus(&mut queue), 1);
        assert!(!mm.config.state_read().disabled_issis.contains(&100));
    }

    #[test]
    fn plain_return_of_a_dropped_radio_is_not_asked_for_its_groups() {
        let (mut mm, _) = station();
        dropped_radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        mm.client_mgr.update_client_rssi(100, -60.0);
        mm.maybe_reactive_recovery(&mut queue, 100);
        assert_eq!(sent(&mut queue).commands, vec![0]);

        radio_answers_command(&mut mm, &mut queue, 100, None);
        let after_registration = sent(&mut queue);
        assert_eq!((after_registration.accepts, after_registration.report_requests), (1, 0));
        assert_eq!(groups_of(&mut mm, 100), vec![268]);
    }

    #[test]
    fn repeated_group_change_is_commanded_again_once_the_cooldown_has_lapsed() {
        let (mut mm, _) = station();
        dropped_radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        assert_eq!(sent(&mut queue).commands, vec![0]);

        let cooldown = Duration::from_secs(mm.config.config().recovery.reactive_cooldown_secs);
        *mm.reactive_recovery_cooldown.get_mut(&100).unwrap() = Instant::now() - cooldown;
        radio_selects_group(&mut mm, &mut queue, 100, 300);
        let again = sent(&mut queue);
        assert_eq!((again.commands, again.acks), (vec![0], 0));
    }

    #[test]
    fn group_update_of_an_unknown_radio_gets_the_one_recovery_command_and_no_ack() {
        let (mut mm, _) = station();
        let mut queue = MessageQueue::new();
        // The uplink activity already triggered the command; the PDU itself adds nothing.
        radio_selects_group(&mut mm, &mut queue, 200, 300);
        assert_eq!(sent(&mut queue), Sent { commands: vec![1], ..Sent::default() });
        assert!(!mm.client_mgr.client_is_known(200));

        // Reactive recovery switched off: an unknown radio is not commanded and, as the
        // request is not processed, not acknowledged either.
        let (mut mm, _) = station();
        let mut cfg = (*mm.config.config()).clone();
        cfg.recovery.reactive_enabled = false;
        mm.config = SharedConfig::from_parts(cfg, None);
        radio_selects_group(&mut mm, &mut queue, 200, 300);
        assert_eq!(sent(&mut queue), Sent::default());
    }

    #[test]
    fn a_presence_check_on_air_when_the_radio_moves_to_another_station_expects_no_answer() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        let receipt = mm.send_registration_check(&mut queue, 100, true).unwrap();
        mm.client_mgr.queue_registration_command(100, Instant::now());
        mm.registration_probe_receipts.insert(100, receipt.clone());
        receipt.mark_transmitted();
        assert!(!receipt.loss_is_expected());
        mm.rx_prim(
            &mut queue,
            SapMsg {
                sap: Sap::Control,
                src: TetraEntity::Brew,
                dest: TetraEntity::Mm,
                msg: SapMsgInner::MmSubscriberUpdate(MmSubscriberUpdate {
                    issi: 100,
                    groups: Vec::new(),
                    action: BrewSubscriberAction::Deregister,
                }),
            },
        );
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert!(receipt.loss_is_expected());
    }

    #[test]
    fn transmitted_probe_arms_full_grace_and_link_ack_confirms_presence() {
        let (mut mm, _) = station();
        radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        let receipt = mm.send_registration_check(&mut queue, 100, true).unwrap();
        mm.client_mgr.queue_registration_command(100, Instant::now());
        mm.registration_probe_receipts.insert(100, receipt.clone());
        receipt.mark_transmitted();
        let now = Instant::now();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), now, true);
        assert_eq!(
            mm.client_mgr.get_client_by_issi(100).unwrap().grace_expires_at,
            Some(now + Duration::from_secs(60))
        );
        assert!(
            mm.client_mgr
                .collect_registration_checks(3600, 30, now + Duration::from_secs(59))
                .is_empty()
        );
        receipt.mark_acknowledged();
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), Instant::now(), true);
        assert!(!mm.client_mgr.is_pending_command(100));
        assert!(mm.config.state_read().subscribers.is_registered(100));
    }

    #[test]
    fn a_transmitted_probe_still_expires_when_a_discarded_retry_hid_its_current_state() {
        let (mut mm, events) = station();
        radio(&mut mm, 100);
        while events.try_recv().is_some() {}
        let mut queue = MessageQueue::new();
        let receipt = mm.send_registration_check(&mut queue, 100, true).unwrap();
        let queued_at = Instant::now();
        mm.client_mgr.queue_registration_command(100, queued_at);
        mm.registration_probe_receipts.insert(100, receipt.clone());
        // All transitions happen before MM polls, as during an LLC catch-up burst.
        receipt.mark_transmitted();
        receipt.reset();
        receipt.mark_discarded();
        assert!(!receipt.is_transmitted());
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), queued_at, true);
        let deadline = queued_at + Duration::from_secs(60);
        assert_eq!(mm.client_mgr.get_client_by_issi(100).unwrap().grace_expires_at, Some(deadline));
        let before = deadline - Duration::from_secs(1);
        mm.registration_check_last_tick = Some(before - Duration::from_secs(1));
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), before, true);
        assert!(mm.config.state_read().subscribers.is_registered(100));
        mm.drive_registration_checks(&mut queue, TdmaTime::default(), deadline, true);
        assert!(!mm.config.state_read().subscribers.is_registered(100));
        assert!(matches!(events.try_recv(), Some(TelemetryEvent::MsTimeoutDrop { issi: 100 })));
    }

    #[test]
    fn dgna_assign_and_remove_are_reported_on_the_control_channel() {
        // `dgna-report`: the Brew server learns DGNA groups also when given on the dashboard.
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        let (dispatcher, endpoint) = crate::net_control::make_control_link();
        let mut mm = MmBs::new(SharedConfig::from_parts(cfg, None), None, Some(endpoint));
        radio(&mut mm, 100);
        let mut queue = MessageQueue::new();
        assert!(mm.do_dgna(&mut queue, 100, 91, Some("Ops".into()), 0, true));
        assert!(mm.do_dgna(&mut queue, 100, 91, None, 0, false));
        // Refused (out of range): nothing reported.
        assert!(!mm.do_dgna(&mut queue, 100, 0x100_0000, None, 0, true));
        let got = dispatcher.try_recv_responses();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(matches!(&got[0], crate::net_control::ControlResponse::DgnaChanged { issi: 100, gssi: 91, mnemonic: Some(m), assigned: true, .. } if m == "Ops"));
        assert!(matches!(&got[1], crate::net_control::ControlResponse::DgnaChanged { issi: 100, gssi: 91, mnemonic: None, assigned: false, .. }));
    }
}

#[cfg(test)]
#[path = "sc3_tests.rs"]
mod sc3_tests;

#[cfg(test)]
#[path = "radio_state_snapshot_tests.rs"]
mod radio_state_snapshot_tests;
