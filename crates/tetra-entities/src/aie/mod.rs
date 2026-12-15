//! Air interface encryption, security classes 2 and 3 (EN 300 392-7 clause 6). SC2 design:
//! `Docs/aie-class2-plan.md`.
//!
//! Built: the policy and signalling around AIE (phase 1), and TEA1, TB5, TA61 and MAC-layer
//! encryption of signalling and voice. SC3 uses per-subscriber DCKs and one CCK.
//! See Docs/sc3-implementation.md for scope and validation limits.

pub mod cipher;
pub mod ta61;

use tetra_config::bluestation::{CfgAie, StackConfig};
use tetra_pdus::mm::enums::reject_cause::RejectCause;
use tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters;
use tetra_pdus::umac::fields::sysinfo_ext_services::SysinfoExtendedServices;

/// True when this build carries the key stream generator for TEA`tea`. All four generators of
/// set A come from the `tetra-security` crate: TEA1–TEA3 checked against the published reference
/// vectors, TEA4 against the specification's worked examples (no public vectors exist).
/// TEA1 keeps only 32 of its 80 key bits (TETRA:BURST, 2023) and is for research and
/// interoperability with TEA1-only radios; TEA2 or TEA3 are the ones to run where the radios
/// have them, TEA4 for export-grade terminals that carry nothing else.
pub fn ksg_available(tea: u8) -> bool {
    // Set B (TEA5–TEA7) generators exist in tetra-security but the cell cannot run them yet:
    // they need the 192-bit SCKX in the configuration and key store, the 80-bit IV with carrier,
    // LA, colour code and PDU counter, the 34-bit key-stream reservation with MAC address
    // encryption, and K2 authentication (TS 100 392-7 V4.1.1). See Docs/aie-set-b-plan.md.
    tea >= 1
        && tetra_security::ksg::KsgId::from_number(tea - 1).is_some_and(|id| id.supported() && !id.is_set_b())
}

/// Whether the MAC layer encrypts and decrypts. On since phase 2; a cell still runs class 2 only
/// when `[security.aie] class = 2` is configured.
const MAC_ENCRYPTION_READY: bool = true;

/// TB5 (TS 104 053-3 clause 5.23): the encryption key of one carrier, ECK = CK XOR
/// [LA:14 CN:12 CC:6 CN:12 CC:6 CN:12 CC:6 CN:12] (TS 100 392-7 clause 6.3.2.2).
pub fn tb5(ck: &[u8; 10], carrier: u16, location_area: u16, colour_code: u8) -> [u8; 10] {
    let (cn, la, cc) = (carrier as u128 & 0xFFF, location_area as u128 & 0x3FFF, colour_code as u128 & 0x3F);
    let mut mask = la;
    for _ in 0..3 {
        mask = (mask << 12 | cn) << 6 | cc;
    }
    mask = mask << 12 | cn;
    let mut ck_bits = 0u128;
    for &b in ck {
        ck_bits = ck_bits << 8 | b as u128;
    }
    let eck = ck_bits ^ mask;
    std::array::from_fn(|i| (eck >> (8 * (9 - i))) as u8)
}

/// The 29-bit IV of TEA set A (TS 100 392-7 clause 6.3.2.1): IV(0) is the lsb. `tn` is the
/// timeslot 1..=4, `fn_` the frame 1..=18, `mn` the multiframe 1..=60, `hn` the hyperframe.
pub fn iv(tn: u8, fn_: u8, mn: u8, hn: u16, uplink: bool) -> u32 {
    (tn as u32 - 1) | (fn_ as u32) << 2 | (mn as u32) << 7 | (hn as u32 & 0x7FFF) << 13 | (uplink as u32) << 28
}

/// The AIE settings this cell actually runs with: the configured class 2 settings when the KSG
/// they name is available and the MAC can use it, else `None` (class 1, clear).
pub fn effective(cfg: &StackConfig) -> Option<&CfgAie> {
    running(cfg.security.aie.as_ref())
}

/// The encryption a `[security.aie]` section runs on air: `None` for class 1 (or a key stream
/// generator this build does not have).
pub fn running(aie: Option<&CfgAie>) -> Option<&CfgAie> {
    aie.filter(|a| a.enabled && MAC_ENCRYPTION_READY && ksg_available(a.ksg))
}

/// What a security class or cipher key change announces (EN 300 392-7 clauses 4.5.5, 4.5.6):
/// the class on air and its key (class 2: SCKN, SCK-VN and SCK; class 3: CCK-id and CCK).
/// Compare with `debug_with_secrets` so a new key with the same number counts.
pub fn on_air(aie: Option<&CfgAie>) -> Option<(u8, u8, u16, tetra_config::bluestation::CipherKey)> {
    running(aie).map(|a| match &a.class3 {
        Some(c) => (3, 0, c.cck_id, c.cck.clone()),
        None => (2, a.sckn, a.sck_vn, a.sck.clone()),
    })
}

/// One startup line describing the AIE posture, so an operator sees why a configured key is not
/// in use yet.
pub fn posture(cfg: &StackConfig) -> String {
    match (&cfg.security.aie, effective(cfg)) {
        (None, _) => "class 1 (clear) — no [security.aie] configured".to_string(),
        (Some(a), None) if !a.enabled => format!(
            "class 1 (clear) — TEA{} SCKN {} configured but class = 1: the key is only used for over-the-air delivery (OTAR)",
            a.ksg, a.sckn
        ),
        (Some(a), Some(_)) if a.class3.is_some() => format!(
            "class 3 (EXPERIMENTAL) — TEA{}, CCK-id {}, authenticated DCK per radio; encrypted-only",
            a.ksg, a.class3.as_ref().unwrap().cck_id
        ),
        (Some(a), Some(_)) => format!(
            "class 2 (EXPERIMENTAL, not yet proven on air) — TEA{} SCKN {}, clear radios allowed on {} clear group(s){}{}",
            a.ksg,
            a.sckn,
            a.clear_groups.len(),
            if a.ksg == 1 { " — WARNING: TEA1 keeps only 32 key bits and is NOT secure (research/interop only)" } else { "" },
            if cfg.security.swmi_initiated_ciphering { " — SwMI-initiated ciphering ON for SCK-capable radios that register clear" } else { "" }
        ),
        (Some(a), None) if !ksg_available(a.ksg) => format!(
            "class 1 (clear) — [security.aie] asks for class 2 with TEA{}, but this build has no TEA{} key stream generator",
            a.ksg, a.ksg
        ),
        (Some(a), None) => format!(
            "class 1 (clear) — [security.aie] asks for class 2 with TEA{}, but MAC-layer encryption is not finished yet",
            a.ksg
        ),
    }
}

/// The security part of the broadcast: the BS service details "AIE service" bit (D-MLE-SYSINFO)
/// and the SYSINFO extended services element. Without AIE the security classes and the SCKN are
/// zero (EN 300 392-7 Table A.104 note 1).
pub fn sysinfo_security(aie: Option<&CfgAie>) -> (bool, SysinfoExtendedServices) {
    let mut ext = SysinfoExtendedServices {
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
    let Some(aie) = aie else {
        // No air interface encryption on this cell: the security classes and the SCKN "have no
        // meaning and shall be set to zero" (EN 300 392-7 Table A.104 note 1).
        ext.class1_supported = false;
        ext.class2_supported = false;
        ext.sck_n = None;
        return (false, ext);
    };
    // Mixed cell: class 1 stays advertised so radios without AIE still register in clear.
    // SCK number field: 0 … 31, the SCK number itself (EN 300 392-7 Table A.96).
    if aie.class3.is_some() {
        ext.auth_required = true;
        ext.class1_supported = false;
        ext.class2_supported = false;
        ext.class3_supported = true;
        ext.sck_n = None;
        ext.dck_retrieval_during_cell_select = Some(false);
        ext.dck_retrieval_during_cell_reselect = Some(false);
        ext.linked_gck_crypto_periods = Some(false);
        ext.short_gck_vn = Some(0);
    } else {
        ext.sck_n = Some(aie.sckn & 0x1f);
        // Advertise that the cell authenticates. A radio configured to authenticate (observed on
        // Hytera) only performs an *encrypted* registration when the SYSINFO security element says
        // authentication is required; with this False it attaches in clear even on a class-2 cell.
        ext.auth_required = true;
        // Only advertise security class 1 (clear registration) when the cell actually keeps
        // clear groups for keyless radios. On an all-encrypted cell (no clear groups) we
        // advertise class 2 only, so a key-holding radio registers encrypted instead of
        // seeing "class 1 is allowed" and falling back to a clear registration (observed on
        // Hytera; Motorola ignores the class-1 offer and uses class 2 regardless).
        ext.class1_supported = !aie.clear_groups.is_empty();
    }
    (true, ext)
}

/// [`sysinfo_security`] for a whole cell config. The "Authentication" bit of the security element
/// is mandatory and not covered by Table A.104 note 1, so it still tells the truth on a cell
/// without encryption: a class 1 cell that requires authentication (K) says so (note 4: a radio
/// that cannot authenticate should not select it). With authentication optional it stays 0,
/// because radios without a key still register there.
pub fn sysinfo_security_of(cfg: &StackConfig) -> (bool, SysinfoExtendedServices) {
    let (aie_service, mut ext) = sysinfo_security(effective(cfg));
    if !aie_service && cfg.security.authentication == tetra_config::bluestation::sec_security::AuthenticationMode::Required {
        ext.auth_required = true;
    }
    (aie_service, ext)
}

/// The ciphering parameters this cell prefers, sent back in a D-LOCATION UPDATE REJECT that
/// refuses a radio's proposal (EN 300 392-7 clause 6.6.2.1.2).
pub fn preferred_parameters(aie: &CfgAie) -> CipheringParameters {
    if aie.class3.is_some() { CipheringParameters::class3(aie.ksg) }
    else { CipheringParameters::class2(aie.ksg, aie.sckn) }
}

/// Outcome of the ciphering part of a U-LOCATION UPDATE DEMAND.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherDecision {
    /// Register the radio in clear (class 1).
    Clear,
    /// Register the radio encrypted with these parameters.
    Encrypted(CipheringParameters),
    /// Refuse the registration with this cause.
    Reject(RejectCause),
    /// The cell does not run AIE but the radio asked for ciphering: handled as before (dropped).
    Unsupported,
}

/// Decide how a registering radio is ciphered from what it asked for (EN 300 392-7 clause
/// 6.6.2.1: in a class 2 cell the radio proposes KSG and SCKN; unacceptable ones are rejected).
/// `aie` is the cell's effective setting ([`effective`]).
///
/// `ms_sck_capable` is the radio's SCK bit in its class of MS and `swmi_initiated` the
/// `[security] swmi_initiated_ciphering` switch: with both set, a class 2 cell ciphers a radio
/// that registers with cipher control off (SwMI-initiated ciphering). Some terminals (Hytera
/// PT580H observed) never set cipher control themselves and rely on the network to switch
/// their SCK on; a radio that in fact holds no key is dropped back to clear by MM when no
/// encrypted uplink follows (`INFRA_CIPHER_CONFIRM`), so a keyless radio is not left deaf.
pub fn registration_decision(
    aie: Option<&CfgAie>,
    cipher_control: bool,
    params: Option<u64>,
    ms_sck_capable: bool,
    swmi_initiated: bool,
) -> CipherDecision {
    if !cipher_control {
        // Cipher control false is a class 1 registration (clause 6.6.2.1.1): the radio stays clear.
        // EN 300 392-7 has no SwMI-initiated ciphering of such a radio; it would not know the key
        // stream is on and could not decode its own downlink — unless the cell is class 3, or the
        // operator opted into SwMI-initiated ciphering for radios that are built that way (below).
        // A class 3 cell is encrypted only: a radio that offers no ciphering is told "ciphering
        // required", the cause EN 300 392-7 clause 6.7.4 gives for it (the radio may then choose
        // parameters and register again), not "requested cipher key type not available", which
        // answers a proposed key type the cell does not run.
        if aie.is_some_and(|a| a.class3.is_some()) {
            return CipherDecision::Reject(RejectCause::CipheringRequired);
        }
        if let Some(a) = aie {
            if swmi_initiated && ms_sck_capable && a.class3.is_none() {
                return CipherDecision::Encrypted(CipheringParameters::class2(a.ksg, a.sckn));
            }
        }
        return CipherDecision::Clear;
    }
    let Some(aie) = aie else {
        return CipherDecision::Unsupported;
    };
    let Some(params) = params.map(CipheringParameters::from_bits) else {
        return CipherDecision::Reject(RejectCause::MandatoryElementError);
    };
    if params.class3 != aie.class3.is_some() {
        return CipherDecision::Reject(RejectCause::RequestedCipherKeyTypeNotAvailable);
    }
    if params.tea() != Some(aie.ksg) {
        return CipherDecision::Reject(RejectCause::IdentifiedCipherKsgNotSupported);
    }
    if !params.class3 && params.sckn() != Some(aie.sckn) {
        return CipherDecision::Reject(RejectCause::IdentifiedCipherKeyNotAvailable);
    }
    // SC3 capability bits are an MS advertisement, not downlink parameters.
    // EN 300 392-7 A.8.12 requires these five bits to be zero on the downlink.
    CipherDecision::Encrypted(if params.class3 { CipheringParameters::class3(aie.ksg) } else { params })
}

/// Mixed-cell rule: clear and encrypted radios never talk to each other (individual calls, SDS,
/// status). `None` = the party's mode is unknown (not registered here, e.g. a network party),
/// which this rule does not block.
pub fn may_communicate(a_encrypted: Option<bool>, b_encrypted: Option<bool>) -> bool {
    match (a_encrypted, b_encrypted) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Mixed-cell rule for groups: an encrypted radio uses only encrypted groups and a clear radio
/// only the configured clear groups. Without AIE every group is open to every radio.
pub fn may_use_group(aie: Option<&CfgAie>, radio_encrypted: bool, gssi: u32) -> bool {
    match aie {
        None => true,
        Some(aie) => aie.is_clear_group(gssi) != radio_encrypted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::CipherKey;

    #[test]
    fn swmi_initiated_ciphering_only_with_the_switch_and_capability() {
        let a = aie();
        let class2 = CipheringParameters::class2(a.ksg, a.sckn);
        // Switch off: a clear registration stays clear whatever the radio can do.
        assert_eq!(registration_decision(Some(&a), false, None, true, false), CipherDecision::Clear);
        // Switch on, radio without SCK capability (keyless clear radio on a mixed cell): clear.
        assert_eq!(registration_decision(Some(&a), false, None, false, true), CipherDecision::Clear);
        // Switch on, SCK-capable radio registering clear: ciphered with the cell's parameters.
        assert_eq!(registration_decision(Some(&a), false, None, true, true), CipherDecision::Encrypted(class2));
        // No AIE on the cell: nothing to initiate.
        assert_eq!(registration_decision(None, false, None, true, true), CipherDecision::Clear);
        // A radio that asks for ciphering itself is unaffected by the switch.
        assert_eq!(registration_decision(Some(&a), true, Some(class2.to_bits()), true, true), CipherDecision::Encrypted(class2));
    }

    fn aie() -> CfgAie {
        CfgAie {
            class3: None,
        enabled: true,
            ksg: 1,
            sckn: 3,
            sck: CipherKey([0; 10]),
            sck_vn: 0,
            clear_groups: vec![100],
        }
    }

    /// The authentication bit is not zeroed by Table A.104 note 1: a clear cell that requires K
    /// broadcasts "authentication required" (note 4), an optional one does not.
    #[test]
    fn clear_cell_with_required_authentication_says_so() {
        use tetra_config::bluestation::sec_security::AuthenticationMode;
        for (mode, expected) in [
            (AuthenticationMode::Off, false),
            (AuthenticationMode::Optional, false),
            (AuthenticationMode::Required, true),
        ] {
            let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
            cfg.security.aie = None;
            cfg.security.authentication = mode;
            let (aie_service, ext) = sysinfo_security_of(&cfg);
            assert!(!aie_service);
            assert_eq!(ext.auth_required, expected, "{mode:?}");
            assert!(!ext.class1_supported && !ext.class2_supported && !ext.class3_supported, "note 1 still zeroes the classes");
            assert_eq!(ext.sck_n, None);
        }
    }

    #[test]
    fn no_aie_broadcast_has_zero_security_classes() {
        let (aie_service, ext) = sysinfo_security(None);
        assert!(!aie_service);
        // Table A.104 note 1: no meaning without AIE, set to zero.
        assert!(!ext.auth_required && !ext.class1_supported && !ext.class2_supported && !ext.class3_supported);
        assert_eq!(ext.sck_n, None);
        let mut b = tetra_core::BitBuffer::new_autoexpand(20);
        ext.to_bitbuf(&mut b);
        b.seek(0);
        assert_eq!(b.read_field(8, "security information").unwrap(), 0, "all 8 bits of the security element are zero");
        let (aie_service, ext) = sysinfo_security(Some(&aie()));
        assert!(aie_service);
        assert_eq!(ext.sck_n, Some(3));
        assert!(ext.class1_supported && ext.class2_supported && ext.auth_required);
    }

    #[test]
    fn registration_follows_the_configured_key() {
        let a = aie();
        let ok = CipheringParameters::class2(1, 3);
        // A class 1 registration (cipher control false) stays clear on a class 2 cell, also for an
        // SCK-capable radio: EN 300 392-7 has no SwMI-initiated ciphering (clause 6.6.2.1.1).
        assert_eq!(registration_decision(Some(&a), false, None, false, false), CipherDecision::Clear);
        assert_eq!(registration_decision(None, true, Some(ok.to_bits()), false, false), CipherDecision::Unsupported);
        assert_eq!(registration_decision(Some(&a), true, Some(ok.to_bits()), false, false), CipherDecision::Encrypted(ok));
        assert_eq!(
            registration_decision(Some(&a), true, Some(CipheringParameters::class2(2, 3).to_bits()), false, false),
            CipherDecision::Reject(RejectCause::IdentifiedCipherKsgNotSupported)
        );
        assert_eq!(
            registration_decision(Some(&a), true, Some(CipheringParameters::class2(1, 4).to_bits()), false, false),
            CipherDecision::Reject(RejectCause::IdentifiedCipherKeyNotAvailable)
        );
        assert_eq!(
            registration_decision(Some(&a), true, Some(0b0000_1_00000), false, false),
            CipherDecision::Reject(RejectCause::RequestedCipherKeyTypeNotAvailable)
        );
    }

    /// Class 3 cell: no ciphering offered -> "ciphering required"; class 2 proposed -> "requested
    /// cipher key type not available" (EN 300 392-7 clause 6.7.4).
    #[test]
    fn class3_cell_asks_a_clear_radio_for_ciphering() {
        let mut a = aie();
        a.ksg = 2;
        a.class3 = Some(tetra_config::bluestation::sec_security::CfgClass3 { cck: CipherKey([1; 10]), cck_id: 1 });
        assert_eq!(registration_decision(Some(&a), false, None, false, false), CipherDecision::Reject(RejectCause::CipheringRequired));
        assert_eq!(
            registration_decision(Some(&a), true, Some(CipheringParameters::class2(2, 3).to_bits()), false, false),
            CipherDecision::Reject(RejectCause::RequestedCipherKeyTypeNotAvailable)
        );
        assert_eq!(
            registration_decision(Some(&a), true, Some(CipheringParameters::class3(2).to_bits()), false, false),
            CipherDecision::Encrypted(CipheringParameters::class3(2))
        );
    }

    #[test]
    fn clear_and_encrypted_never_meet() {
        assert!(may_communicate(Some(true), Some(true)));
        assert!(may_communicate(Some(false), Some(false)));
        assert!(!may_communicate(Some(true), Some(false)));
        assert!(may_communicate(Some(true), None));

        let a = aie();
        assert!(may_use_group(Some(&a), false, 100));
        assert!(!may_use_group(Some(&a), true, 100));
        assert!(may_use_group(Some(&a), true, 200));
        assert!(!may_use_group(Some(&a), false, 200));
        assert!(may_use_group(None, false, 200));
    }

    /// Known answers from MidnightBlueLabs/TETRA_crypto `tb5()`.
    #[test]
    fn tb5_known_answers() {
        let ck = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23];
        assert_eq!(tb5(&ck, 3681, 2, 1), [0x01, 0x28, 0xDD, 0x26, 0x6F, 0xBB, 0xB4, 0x6B, 0x1F, 0x42]);
        assert_eq!(tb5(&ck, 1521, 1, 1), [0x01, 0x26, 0x39, 0x26, 0xD6, 0xBB, 0x9A, 0x2B, 0x14, 0xD2]);
        assert_eq!(tb5(&ck, 4095, 16383, 63), [0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32, 0x10, 0xFE, 0xDC]);
    }

    /// Operator-supplied TB5 vectors.
    #[test]
    fn tb5_supplied_vectors() {
        let cases: [(u16, u16, u8, [u8; 10], [u8; 10]); 4] = [
            (0x02BC, 0x1DCC, 0x05, [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0xAA, 0xBB], [0x76, 0x13, 0xEA, 0x62, 0xA2, 0x6A, 0x87, 0x1F, 0xF8, 0x07]),
            (0x0DE8, 0x3AF0, 0x16, [0xBD, 0xF8, 0xE8, 0xD4, 0x7C, 0xA2, 0xED, 0xAE, 0x0C, 0xFB], [0x56, 0x3B, 0x92, 0xC2, 0xA2, 0x27, 0x5A, 0x0F, 0x61, 0x13]),
            (0x0DF7, 0x29E2, 0x22, [0x8A, 0x41, 0xC5, 0x61, 0x75, 0xBF, 0xBE, 0x35, 0x68, 0x91], [0x2D, 0xCA, 0xB8, 0x83, 0xAA, 0xC7, 0x09, 0xEB, 0x45, 0x66]),
            (0x0757, 0x082E, 0x3F, [0xBA, 0x3E, 0x06, 0x96, 0xE8, 0x3D, 0x16, 0x60, 0x89, 0x89], [0x9A, 0x87, 0xD3, 0x69, 0x9D, 0x42, 0xCB, 0x3F, 0x7E, 0xDE]),
        ];
        for (cn, la, cc, ck, eck) in cases {
            assert_eq!(tb5(&ck, cn, la, cc), eck, "CN {cn:03X} LA {la:04X} CC {cc:02X}");
        }
    }

    #[test]
    fn iv_layout() {
        assert_eq!(iv(1, 1, 1, 0, false), 1 << 2 | 1 << 7);
        assert_eq!(iv(4, 18, 60, 0x7FFF, true), 3 | 18 << 2 | 60 << 7 | 0x7FFF << 13 | 1 << 28);
        assert_eq!(iv(1, 1, 1, 0x8001, false) >> 13, 1, "only the 15 lsbs of the hyperframe");
    }

    #[test]
    fn configured_aie_turns_class2_on() {
        let toml = r#"
config_version = "0.6"
stack_mode = "Bs"

[phy_io]
backend = "None"

[net_info]
mcc = 901
mnc = 9999

[cell_info]
main_carrier = 1521
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1

[security.aie]
class = 2
sck = "0123456789ABCDEF0123"
clear_groups = [100]
"#;
        let cfg = tetra_config::bluestation::parsing::from_toml_str(toml).unwrap();
        assert_eq!(cfg.security.aie.as_ref().map(|a| a.clear_groups.clone()), Some(vec![100]));
        assert!(effective(&cfg).is_some());
        assert!(posture(&cfg).starts_with("class 2"));
    }
}
