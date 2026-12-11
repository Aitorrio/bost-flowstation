use super::*;
use tetra_config::bluestation::sec_security::{CfgAie, CfgClass3, CipherKey, SubscriberKey};
use tetra_pdus::mm::pdus::otar_cck::AuthenticationUplink;
use tetra_security::taa1::{ta11, ta12, ta32};

#[test]
fn r2_returning_radio_pins_registration_transport_and_replaces_dck_after_ack() {
    for encrypted in [false, true] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        let old = [0x13; 10];
        mm.client_mgr.try_register_client(MS, true).unwrap();
        mm.config.state_write().subscribers.register(MS);
        mm.config.state_write().subscribers.set_encrypted(MS, true);
        mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
        let obsolete = TxReporter::new();
        mm.dck.insert(MS, SecCipherKey([0x24; 10]));
        mm.replace_pending_ciphering(MS, Some(CipheringParameters::class3(2)), obsolete.clone());
        let mut request = registration(MS, None);
        if let SapMsgInner::LmmMleUnitdataInd(p) = &mut request.msg { p.encrypted = encrypted; }
        mm.rx_u_location_update_demand(&mut q, request);
        let SapMsgInner::LmmMleUnitdataReq(challenge) = q.pop_front().unwrap().msg else { panic!("challenge") };
        assert_eq!(challenge.encryption_override, Some(encrypted));
        obsolete.mark_transmitted();
        obsolete.mark_acknowledged();
        mm.process_pending_ciphering();
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, old, "obsolete accept cannot activate its DCK");
        let (res1, new_dck) = answer(&mm, &K);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
        let mut responses = MessageQueue::new();
        while let Some(message) = q.pop_front() {
            if let SapMsgInner::LmmMleUnitdataReq(p) = &message.msg { assert_eq!(p.encryption_override, Some(encrypted)); }
            responses.push_back(message);
        }
        let (_, receipt) = accept(&mut responses);
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, old);
        assert_eq!(mm.config.state_read().subscribers.encrypted(MS), Some(true));
        receipt.mark_transmitted(); receipt.mark_acknowledged();
        mm.process_pending_ciphering();
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, new_dck);
        assert!(!mm.registration_encryption.contains_key(&MS));
    }
}

fn group_report(groups: &[u32], replace: bool) -> SapMsg {
    let pdu = UAttachDetachGroupIdentity {
        group_identity_report: false, group_identity_attach_detach_mode: replace,
        group_report_response: Some(tetra_core::typed_pdu_fields::Type3FieldGeneric { field_id: 4, len: 1, data: 0 }),
        group_identity_uplink: if groups.is_empty() { None } else { Some(groups.iter().map(|&gssi| GroupIdentityUplink {
            class_of_usage: Some(4), group_identity_detachment_uplink: None,
            gssi: Some(gssi), address_extension: None, vgssi: None,
        }).collect()) },
        proprietary: None,
    };
    let mut message = registration(MS, None);
    if let SapMsgInner::LmmMleUnitdataInd(p) = &mut message.msg {
        p.sdu = BitBuffer::new_autoexpand(512); pdu.to_bitbuf(&mut p.sdu).unwrap(); p.sdu.seek(0);
    }
    message
}

#[test]
fn r2_group_replacement_preserves_unchanged_affiliations_and_removes_only_missing() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.client_mgr.try_register_client(MS, true).unwrap();
    mm.config.state_write().subscribers.register(MS);
    mm.config.state_write().subscribers.set_encrypted(MS, true);
    for g in [268, 269] {
        mm.client_mgr.client_group_attach(MS, g, true).unwrap();
        mm.config.state_write().subscribers.affiliate(MS, g);
    }
    for _ in 0..2 {
        mm.rx_u_attach_detach_group_identity(&mut q, group_report(&[268, 270], true));
        while let Some(m) = q.pop_front() {
            if let SapMsgInner::MmSubscriberUpdate(u) = m.msg {
                // The unchanged group never flaps: no deaffiliation, nothing towards the network.
                // CMCE alone hears that it was attached again (late-entry D-SETUP repeat).
                if u.groups.contains(&268) {
                    assert_eq!((m.dest, u.action), (TetraEntity::Cmce, BrewSubscriberAction::Affiliate), "unchanged group must never flap");
                }
                if u.action == BrewSubscriberAction::Deaffiliate { assert_eq!(u.groups, vec![269]); }
            }
        }
        let mut groups = mm.config.state_read().subscribers.attached_groups_of(MS); groups.sort();
        assert_eq!(groups, vec![268, 270]);
    }
    mm.rx_u_attach_detach_group_identity(&mut q, group_report(&[], true));
    assert!(mm.config.state_read().subscribers.attached_groups_of(MS).is_empty());
}

#[test]
fn r2_group_report_cannot_register_unknown_radio_without_authentication() {
    for groups in [vec![], vec![268]] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        mm.rx_u_attach_detach_group_identity(&mut q, group_report(&groups, true));
        assert!(!mm.client_mgr.client_is_known(MS));
        assert!(!mm.config.state_read().subscribers.is_registered(MS));
        assert!(mm.config.state_read().sc3_dcks.is_empty());
        // Not acknowledged: the radio is asked to register and report its groups (clause 16.4.3).
        let SapMsgInner::LmmMleUnitdataReq(mut p) = q.pop_front().unwrap().msg else { panic!("command") };
        assert_eq!(p.sdu.read_field(4, "pdu_type").unwrap(), tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateCommand.into_raw());
        assert_eq!(p.sdu.read_field(1, "group_report").unwrap(), 1);
        assert!(q.pop_front().is_none());
    }
}

#[test]
fn r2_repeated_group_report_restores_registry_after_presence_timeout() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.client_mgr.try_register_client(MS, true).unwrap();
    mm.client_mgr.client_group_attach(MS, 268, true).unwrap();
    mm.config.state_write().subscribers.register(MS);
    mm.config.state_write().subscribers.set_encrypted(MS, true);
    mm.rx_u_attach_detach_group_identity(&mut q, group_report(&[268], true));
    assert_eq!(mm.config.state_read().subscribers.attached_groups_of(MS), vec![268]);
    let mut restored = false;
    while let Some(m) = q.pop_front() {
        restored |= matches!(&m.msg, SapMsgInner::MmSubscriberUpdate(u) if u.action == BrewSubscriberAction::Affiliate && u.groups == vec![268]);
    }
    assert!(restored);
}

const MS: u32 = 100;
const K: [u8; 16] = [0x57; 16];
const CCK: [u8; 10] = [0x62; 10];

#[test]
fn r3_recovery_command_cannot_hold_new_itsi_attach_dck_after_accept_ack() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    // Log 10:21:10: an old encrypted detach is retried after the DCK was removed.
    // Reactive recovery requests a group report before the radio starts its new attach.
    mm.send_d_location_update_command(&mut q, MS, 0);
    assert!(mm.group_report_in_flight.contains_key(&MS));
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, dck) = answer(&mm, &K);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
    let (_, receipt) = accept(&mut q);
    receipt.mark_transmitted();
    receipt.mark_acknowledged();
    mm.process_pending_ciphering();
    assert_eq!(mm.config.state_read().sc3_dcks.get(&MS).map(|k| k.0), Some(dck));
    assert_eq!(mm.config.state_read().subscribers.encrypted(MS), Some(true));
}

#[test]
fn r3_sc3_group_report_cannot_replace_the_authentication_result_receipt() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, dck) = answer(&mm, &K);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
    let (_, receipt) = accept(&mut q);
    mm.mark_group_report_pending(MS);
    assert!(!mm.pending_ciphering[&MS].awaiting_group_report);
    assert!(mm.prepare_group_report_completion(MS).is_none());
    receipt.mark_transmitted(); receipt.mark_acknowledged();
    mm.process_pending_ciphering();
    assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, dck);
}

#[test]
fn r3_each_return_authenticates_fresh_duplicates_keep_the_current_challenge() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    let mut previous_challenge = None;
    let mut previous_dck = None;
    // Repeat the actual mutual-authentication path, including a DMO detach.
    for _ in 0..3 {
        mm.send_d_location_update_command(&mut q, MS, 0);
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        let challenge = mm.auth_pending[&MS].challenge.rand1;
        assert_ne!(Some(challenge), previous_challenge);
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        assert_eq!(mm.auth_pending[&MS].challenge.rand1, challenge);
        let (res1, _) = answer(&mm, &K);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse {
            res1, rand2: Some([0x35; 10]), proprietary: None,
        });
        assert!(mm.config.state_read().sc3_dcks.is_empty());
        mm.rx_u_authentication_result(&mut q, MS, 0, transmitted_ack(), UAuthenticationResult { r2: true, res1: None, proprietary: None });
        let (pdu, receipt) = accept(&mut q);
        assert!(pdu.security_downlink.is_none(), "no Security downlink in the mutual SC3 accept");
        let dck = mm.pending_ciphering[&MS].dck.as_ref().unwrap().0;
        assert_ne!(Some(dck), previous_dck);
        let cck = pdu.authentication_downlink.unwrap().cck.unwrap();
        assert_eq!(ta32(&cck.sealed, cck.cck_id, &dck), Ok(CCK));
        receipt.mark_transmitted(); mm.process_pending_ciphering();
        assert!(mm.config.state_read().sc3_dcks.is_empty());
        receipt.mark_acknowledged(); mm.process_pending_ciphering();
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, dck);
        assert_eq!(mm.config.state_read().sc3_status[&MS].phase, "active");
        let mut detach = registration(MS, None);
        if let SapMsgInner::LmmMleUnitdataInd(p) = &mut detach.msg {
            p.encrypted = true;
            p.sdu = BitBuffer::new_autoexpand(32);
            UItsiDetach { address_extension: None, proprietary: None }.to_bitbuf(&mut p.sdu).unwrap();
            p.sdu.seek(0);
        }
        mm.rx_u_itsi_detach(&mut q, detach);
        assert!(!mm.config.state_read().subscribers.is_registered(MS));
        assert!(mm.config.state_read().sc3_dcks.is_empty());
        assert!(!mm.auth_passed.contains_key(&MS));
        previous_challenge = Some(challenge); previous_dck = Some(dck);
    }
}

#[test]
fn r3_standalone_authentication_cannot_bypass_the_next_registration_challenge() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_authentication_demand(&mut q, MS, 0, UAuthenticationDemand { rand2: [0x42; 10], proprietary: None });
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_result(&mut q, MS, 0, transmitted_ack(), UAuthenticationResult { r2: true, res1: Some(res1), proprietary: None });
    let receipt = mm.auth_ack_pending[&MS].1.clone();
    receipt.mark_transmitted(); receipt.mark_acknowledged();
    mm.process_authentication_acks(&mut q);
    assert!(mm.config.state_read().sc3_dcks.contains_key(&MS));
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    assert!(mm.auth_pending.contains_key(&MS), "each new registration must prove K again");
    assert!(!mm.pending_ciphering.contains_key(&MS));
}

fn station() -> MmBs {
    let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
    cfg.security.authentication = AuthenticationMode::Required;
    cfg.security.subscribers = vec![SubscriberKey { issi: MS, k: K }];
    cfg.security.issi_whitelist.clear();
    cfg.security.whitelist_mode = tetra_config::bluestation::sec_security::WhitelistMode::Open;
    cfg.security.aie = Some(CfgAie {
        enabled: true,
        ksg: 2,
        sck: CipherKey([0; 10]),
        sckn: 1,
        sck_vn: 0,
        clear_groups: vec![],
        class3: Some(CfgClass3 {
            cck: CipherKey(CCK),
            cck_id: 42,
        }),
    });
    MmBs::new(SharedConfig::from_parts(cfg, None), None, None)
}

fn registration(issi: u32, rand2: Option<[u8; 10]>) -> SapMsg {
    let pdu = ULocationUpdateDemand {
        location_update_type: LocationUpdateType::ItsiAttach,
        request_to_append_la: false,
        cipher_control: true,
        ciphering_parameters: Some(CipheringParameters::class3(2).to_bits()),
        class_of_ms: None,
        energy_saving_mode: None,
        la_information: None,
        ssi: Some(issi as u64),
        address_extension: None,
        group_identity_location_demand: None,
        group_report_response: None,
        authentication_uplink: Some(AuthenticationUplink { ck_request: true, rand2 }),
        extended_capabilities: None,
        proprietary: None,
    };
    let mut sdu = BitBuffer::new_autoexpand(512);
    pdu.to_bitbuf(&mut sdu).unwrap();
    sdu.seek(0);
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

fn answer(mm: &MmBs, key: &[u8; 16]) -> ([u8; 4], [u8; 10]) {
    let p = mm.auth_pending.get(&MS).unwrap();
    let a = ta12(&ta11(key, &p.challenge.rs), &p.challenge.rand1);
    (a.res, a.dck)
}

fn accept(queue: &mut MessageQueue) -> (DLocationUpdateAccept, TxReporter) {
    while let Some(m) = queue.pop_front() {
        if let SapMsgInner::LmmMleUnitdataReq(mut req) = m.msg {
            if req.sdu.peek_bits(4) == Some(tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DLocationUpdateAccept.into_raw()) {
                return (DLocationUpdateAccept::from_bitbuf(&mut req.sdu).unwrap(), req.tx_reporter.unwrap());
            }
        }
    }
    panic!("no location update accept");
}

#[test]
fn sc3_registration_seals_cck_and_activates_dck_only_after_ack() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, dck) = answer(&mm, &K);
    mm.rx_u_authentication_response(
        &mut q,
        MS,
        0,
        UAuthenticationResponse {
            res1,
            rand2: None,
            proprietary: None,
        },
    );
    let (pdu, receipt) = accept(&mut q);
    // EN 300 392-7 A.7.3: the Security downlink carries R1 and request flags, never the ciphering
    // parameters; sent with them it told the radio R1 = 0 next to the Authentication downlink's
    // R1 = 1. The accept carries the result in the Authentication downlink only.
    assert!(pdu.security_downlink.is_none(), "no Security downlink in the SC3 accept");
    let cck = pdu.authentication_downlink.unwrap().cck.unwrap();
    assert_eq!(cck.cck_id, 42);
    assert_eq!(ta32(&cck.sealed, cck.cck_id, &dck), Ok(CCK));
    assert!(mm.config.state_read().sc3_dcks.is_empty());
    receipt.mark_transmitted();
    mm.process_pending_ciphering();
    assert!(mm.config.state_read().sc3_dcks.is_empty());
    receipt.mark_acknowledged();
    mm.process_pending_ciphering();
    assert_eq!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, dck);
    assert_eq!(mm.config.state_read().subscribers.encrypted(MS), Some(true));
    mm.clear_registration_transients(MS);
    assert!(mm.config.state_read().sc3_dcks.is_empty());
    assert!(!mm.dck.contains_key(&MS));
}

#[test]
fn sc3_embedded_rand2_is_answered_and_both_dck_halves_are_used() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    let rand2 = [0x19; 10];
    mm.rx_u_location_update_demand(&mut q, registration(MS, Some(rand2)));
    let (res1, dck1) = answer(&mm, &K);
    let p = mm.auth_pending.get(&MS).unwrap();
    let dck2 = answer_ms_challenge(&AuthKey(K), &p.challenge.rs, &rand2).dck2;
    let expected = derive_dck(Some(&dck1), Some(&dck2));
    mm.rx_u_authentication_result(
        &mut q,
        MS,
        0, transmitted_ack(),
        UAuthenticationResult {
            r2: true,
            res1: Some(res1),
            proprietary: None,
        },
    );
    let (pdu, receipt) = accept(&mut q);
    let cck = pdu.authentication_downlink.unwrap().cck.unwrap();
    assert_eq!(ta32(&cck.sealed, cck.cck_id, &expected.0), Ok(CCK));
    receipt.mark_transmitted();
    receipt.mark_acknowledged();
    mm.process_pending_ciphering();
    assert_eq!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, expected.0);
}

#[test]
fn sc3_wrong_key_unknown_subscriber_and_expired_response_never_publish_dck() {
    for expired in [false, true] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        let (res1, _) = answer(&mm, if expired { &K } else { &[0x88; 16] });
        if expired {
            mm.auth_pending.get_mut(&MS).unwrap().started = Instant::now() - T354 - Duration::from_secs(1);
        }
        mm.rx_u_authentication_response(
            &mut q,
            MS,
            0,
            UAuthenticationResponse {
                res1,
                rand2: None,
                proprietary: None,
            },
        );
        assert!(mm.dck.is_empty());
        assert!(mm.config.state_read().sc3_dcks.is_empty());
        assert!(mm.pending_ciphering.is_empty());
    }
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(101, None));
    assert!(mm.auth_pending.is_empty());
    assert!(!mm.client_mgr.client_is_known(101));
}

#[test]
fn sc3_mutual_response_waits_for_positive_r2() {
    for r2 in [true, false] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        let (res1, _) = answer(&mm, &K);
        mm.rx_u_authentication_response(
            &mut q,
            MS,
            0,
            UAuthenticationResponse {
                res1,
                rand2: Some([0x35; 10]),
                proprietary: None,
            },
        );
        assert!(mm.dck.is_empty());
        assert!(mm.auth_result_pending.contains_key(&MS));
        mm.rx_u_authentication_result(
            &mut q,
            MS,
            0, transmitted_ack(),
            UAuthenticationResult {
                r2,
                res1: None,
                proprietary: None,
            },
        );
        assert_eq!(mm.dck.contains_key(&MS), r2);
        assert_eq!(mm.pending_ciphering.contains_key(&MS), r2);
    }
}

#[test]
fn sc3_standalone_rekey_retains_old_dck_until_result_ack() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    let old = [0x99; 10];
    mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
    mm.rx_u_authentication_demand(
        &mut q,
        MS,
        0,
        UAuthenticationDemand {
            rand2: [0x42; 10],
            proprietary: None,
        },
    );
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_result(
        &mut q,
        MS,
        0, transmitted_ack(),
        UAuthenticationResult {
            r2: true,
            res1: Some(res1),
            proprietary: None,
        },
    );
    let receipt = mm.auth_ack_pending.get(&MS).unwrap().1.clone();
    receipt.mark_transmitted();
    mm.process_authentication_acks(&mut q);
    assert_eq!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, old);
    receipt.mark_acknowledged();
    mm.process_authentication_acks(&mut q);
    assert_ne!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, old);
    assert!(mm.auth_ack_pending.is_empty());
}

#[test]
fn sc3_registration_ack_is_bound_to_its_own_dck_and_expired_ack_cannot_activate() {
    for expired in [false, true] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        let (res1, registered_dck) = answer(&mm, &K);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
        let (_, receipt) = accept(&mut q);
        // A later exchange must not supply the key for an earlier ACK.
        mm.dck.insert(MS, SecCipherKey([0xE1; 10]));
        if expired {
            mm.pending_ciphering.get_mut(&MS).unwrap().started = Instant::now() - CIPHERING_ACK_TIMEOUT;
        }
        receipt.mark_transmitted();
        receipt.mark_acknowledged();
        mm.process_pending_ciphering();
        let state = mm.config.state_read();
        if expired {
            assert!(!state.sc3_dcks.contains_key(&MS));
            assert_eq!(state.sc3_status[&MS].phase, "timeout");
        } else {
            assert_eq!(state.sc3_dcks[&MS].0, registered_dck);
            assert_eq!(state.sc3_status[&MS].phase, "active");
        }
    }
}

#[test]
fn sc3_rejection_while_waiting_for_r2_cancels_registration_and_keeps_active_key() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    let old = [0x39; 10];
    mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse {
        res1, rand2: Some([0x25; 10]), proprietary: None,
    });
    assert!(mm.auth_result_pending.contains_key(&MS));
    mm.rx_u_authentication_reject(&mut q, MS, 0, UAuthenticationReject {
        reject_reason: AuthenticationRejectReason::AuthenticationNotSupported,
    });
    assert!(mm.auth_result_pending.is_empty());
    assert!(mm.pending_ciphering.is_empty());
    assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, old);
    assert_eq!(mm.config.state_read().sc3_status[&MS].phase, "failed");
}

#[test]
fn sc3_registration_blocks_overlapping_standalone_authentication() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
    let (_, receipt) = accept(&mut q);
    mm.rx_u_authentication_demand(&mut q, MS, 0, UAuthenticationDemand { rand2: [0x41; 10], proprietary: None });
    assert!(mm.auth_pending.is_empty());
    receipt.mark_transmitted();
    receipt.mark_acknowledged();
    mm.rx_u_authentication_demand(&mut q, MS, 0, UAuthenticationDemand { rand2: [0x41; 10], proprietary: None });
    assert!(mm.auth_pending.contains_key(&MS));
    assert!(mm.config.state_read().sc3_dcks.contains_key(&MS));
}

fn otar_message(sub_type: OtarSubType, fields: &[(u64, usize)]) -> SapMsg {
    let mut msg = registration(MS, None);
    if let SapMsgInner::LmmMleUnitdataInd(prim) = &mut msg.msg {
        let mut b = BitBuffer::new_autoexpand(128);
        b.write_bits(tetra_pdus::mm::enums::mm_pdu_type_ul::MmPduTypeUl::UOtar.into_raw(), 4);
        b.write_bits(sub_type.into_raw(), 4);
        for &(value, bits) in fields { b.write_bits(value, bits); }
        b.write_bit(0); // no optional elements
        b.seek(0);
        prim.sdu = b;
        prim.encrypted = true;
    }
    msg
}

#[test]
fn sc3_cck_demand_uses_active_dck_and_never_an_unconfirmed_candidate() {
    for active in [false, true] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        let old = [0x13; 10];
        let candidate = [0xF1; 10];
        mm.dck.insert(MS, SecCipherKey(candidate));
        if active {
            mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
            mm.config.state_write().subscribers.register(MS);
            mm.config.state_write().subscribers.set_encrypted(MS,true);
            mm.sc3_phase(MS,"active");
        }
        let la = mm.config.config().cell.location_area;
        mm.rx_u_otar(&mut q, otar_message(OtarSubType::CckDemandProvide, &[(la as u64, 14)]));
        let SapMsgInner::LmmMleUnitdataReq(mut response) = q.pop_front().unwrap().msg else { panic!("no OTAR response") };
        response.sdu.read_field(8, "OTAR header").unwrap();
        assert_eq!(response.sdu.read_field(1, "CCK supplied").unwrap(), active as u64);
        if active {
            let cck = CckInformation::from_bitbuf(&mut response.sdu).unwrap();
            assert_eq!(ta32(&cck.sealed, cck.cck_id, &old), Ok(CCK));
            assert!(ta32(&cck.sealed, cck.cck_id, &candidate).is_err());
            assert_eq!(mm.config.state_read().sc3_status[&MS].cck, "sent");
        } else { assert!(mm.cck_pending.is_empty()); }
    }
}

#[test]
fn sc3_cck_result_reports_radio_verdict_and_rejection_clears_active_key() {
    for accepted in [false, true] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        mm.config.state_write().subscribers.register(MS);
        mm.config.state_write().subscribers.set_encrypted(MS, true);
        mm.config.state_write().sc3_dcks.insert(MS, CipherKey([0x13; 10]));
        mm.sc3_phase(MS,"active");
        mm.cck_pending.insert(MS, Instant::now());
        mm.rx_u_otar(&mut q, otar_message(OtarSubType::CckResultReject, &[(if accepted { 0 } else { 1 }, 3), (0, 1)]));
        let state = mm.config.state_read();
        assert_eq!(state.sc3_dcks.contains_key(&MS), accepted);
        assert_eq!(state.sc3_status[&MS].cck, if accepted { "accepted" } else { "rejected" });
        if !accepted { assert!(!state.subscribers.is_registered(MS)); }
    }
}

#[test]
fn r4_operator_cck_otar_is_sealed_encrypted_and_waits_for_radio_verdict() {
    let mut mm=station(); let mut q=MessageQueue::new(); let active=[0x17;10];
    mm.otar_cck_provide(&mut q,MS); assert!(q.pop_front().is_none());
    mm.config.state_write().subscribers.register(MS);
    mm.config.state_write().subscribers.set_encrypted(MS,true);
    mm.config.state_write().sc3_dcks.insert(MS,CipherKey(active));
    mm.sc3_phase(MS,"active");
    mm.dck.insert(MS,SecCipherKey([0x19;10])); // candidate is deliberately different
    mm.registration_encryption.insert(MS,false); // stale override must not expose delivery
    mm.otar_cck_provide(&mut q,MS);
    let SapMsgInner::LmmMleUnitdataReq(mut tx)=q.pop_front().unwrap().msg else {panic!("CCK provide")};
    assert_eq!(tx.encryption_override,Some(true));
    tx.sdu.read_field(8,"header").unwrap(); assert_eq!(tx.sdu.read_field(1,"present").unwrap(),1);
    let cck=CckInformation::from_bitbuf(&mut tx.sdu).unwrap();
    assert_eq!(ta32(&cck.sealed,cck.cck_id,&active),Ok(CCK));
    assert_eq!(mm.config.state_read().sc3_status[&MS].cck,"sent");
    mm.otar_cck_provide(&mut q,MS); assert!(q.pop_front().is_none(),"deduplicate clicks");
    let mut clear=otar_message(OtarSubType::CckResultReject,&[(1,3),(0,1)]);
    if let SapMsgInner::LmmMleUnitdataInd(p)=&mut clear.msg {p.encrypted=false;}
    mm.rx_u_otar(&mut q,clear);
    assert!(mm.config.state_read().sc3_dcks.contains_key(&MS),"clear rejection must not erase an active DCK");
    assert!(mm.cck_pending.contains_key(&MS));
    mm.rx_u_otar(&mut q,otar_message(OtarSubType::CckResultReject,&[(0,3),(0,1)]));
    assert_eq!(mm.config.state_read().sc3_status[&MS].cck,"accepted");
    assert!(!mm.cck_pending.contains_key(&MS));
    mm.sc3_phase(MS,"timeout"); mm.otar_cck_provide(&mut q,MS);
    assert!(q.pop_front().is_none(),"old retained DCK is not a healthy new session");
}

#[test]
fn r4_cck_missing_result_never_claims_acceptance_or_expires_dck() {
    for registration in [true,false] {
        let mut mm=station();
        mm.config.state_write().sc3_dcks.insert(MS,CipherKey([0x13;10]));
        mm.sc3_phase(MS,"active");
        mm.sc3_cck(MS,if registration {"registration_sent"} else {"sent"});
        mm.cck_pending.insert(MS,Instant::now()-T_OTAR_RESULT-Duration::from_secs(1));
        mm.expire_authentication();
        let state=mm.config.state_read();
        assert_eq!(state.sc3_status[&MS].cck,if registration {"registration_unconfirmed"} else {"unconfirmed"});
        assert!(state.sc3_dcks.contains_key(&MS));
    }
}

fn transmitted_ack() -> Option<tetra_core::tx_receipt::RxAck> {
    let ack=tetra_core::tx_receipt::RxAck::default(); ack.transmitted.mark_transmitted(); Some(ack)
}

#[test]
fn r4_encrypted_periodic_registration_switches_dck_at_result_ack_before_lu_accept() {
    for delivered in [true,false] {
        let mut mm=station(); let mut q=MessageQueue::new(); let old=[0x51;10];
        mm.config.state_write().subscribers.register(MS);
        mm.config.state_write().subscribers.set_encrypted(MS,true);
        mm.config.state_write().sc3_dcks.insert(MS,CipherKey(old));
        mm.client_mgr.try_register_client(MS,true).unwrap();
        let mut reg=registration(MS,None);
        if let SapMsgInner::LmmMleUnitdataInd(p)=&mut reg.msg {
            p.encrypted=true;
            let mut lu=ULocationUpdateDemand::from_bitbuf(&mut p.sdu).unwrap();
            lu.location_update_type=LocationUpdateType::PeriodicLocationUpdating;
            p.sdu=BitBuffer::new_autoexpand(512); lu.to_bitbuf(&mut p.sdu).unwrap(); p.sdu.seek(0);
        }
        mm.rx_u_location_update_demand(&mut q,reg);
        let (res1,_)=answer(&mm,&K);
        mm.rx_u_authentication_response(&mut q,MS,0,UAuthenticationResponse{res1,rand2:Some([0x35;10]),proprietary:None});
        let new=mm.auth_result_pending[&MS].dck.0;
        let ack=tetra_core::tx_receipt::RxAck::default();
        while q.pop_front().is_some() {}
        mm.rx_u_authentication_result(&mut q,MS,0,Some(ack.clone()),UAuthenticationResult{r2:true,res1:None,proprietary:None});
        assert!(ack.is_standalone(),"final result must get an independently tracked ACK");
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0,old);
        assert!(q.pop_front().is_none(),"do not queue LU accept before old-key ACK transmission");
        assert!(!mm.pending_ciphering.contains_key(&MS));
        if delivered {ack.transmitted.mark_transmitted();} else {ack.transmitted.mark_discarded();}
        mm.process_authentication_acks(&mut q);
        if delivered {
            assert_eq!(mm.config.state_read().sc3_dcks[&MS].0,new,"encrypted LU accept must already use NEW DCK");
            let (accept,receipt)=accept(&mut q);
            let cck=accept.authentication_downlink.unwrap().cck.unwrap();
            assert_eq!(ta32(&cck.sealed,cck.cck_id,&new),Ok(CCK));
            receipt.mark_transmitted();receipt.mark_acknowledged();mm.process_pending_ciphering();
            assert_eq!(mm.config.state_read().sc3_status[&MS].phase,"active");
        } else {
            assert_eq!(mm.config.state_read().sc3_dcks[&MS].0,old);
            assert!(q.pop_front().is_none());
            assert_eq!(mm.config.state_read().sc3_status[&MS].phase,"timeout");
        }
    }
}

/// Motorola radios follow an accepted demand location update at once with their own roaming update
/// and ignore a second challenge; the held update was then never answered (field logs 2026-11-21).
/// A follow-up encrypted under the agreed key within one T354, or in clear within AUTH_PASS_GRACE,
/// is accepted without a new challenge; a later clear one is challenged again.
#[test]
fn follow_up_location_update_right_after_authentication_is_not_challenged_again() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
    let (_, receipt) = accept(&mut q);
    receipt.mark_transmitted(); receipt.mark_acknowledged();
    mm.process_pending_ciphering();
    assert!(mm.config.state_read().subscribers.is_registered(MS));

    for encrypted in [true, false] {
        let mut follow_up = registration(MS, None);
        if let SapMsgInner::LmmMleUnitdataInd(p) = &mut follow_up.msg { p.encrypted = encrypted; }
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, follow_up);
        assert!(!mm.auth_pending.contains_key(&MS), "no new challenge (encrypted = {encrypted})");
        let (pdu, receipt) = accept(&mut q);
        assert!(pdu.authentication_downlink.is_some());
        receipt.mark_transmitted(); receipt.mark_acknowledged();
        mm.process_pending_ciphering();
    }

    // A clear update after the grace period proves nothing: challenge again.
    mm.registration_authenticated.insert(MS, Instant::now() - AUTH_PASS_GRACE - Duration::from_secs(1));
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, registration(MS, None));
    assert!(mm.auth_pending.contains_key(&MS), "a later clear update is challenged");
}

/// Accept with R1 sent, every LLC repeat spent without an ACK: the radio may have taken it and
/// switched, so the station takes the new DCK too (EN 300 392-7 clause 4.5.5.1). A PDU the MAC
/// never put on air proves nothing and keeps the old key.
#[test]
fn sc3_dck_switches_after_the_last_repeat_of_the_r1_accept_without_ack() {
    for lost in [true, false] {
        let mut mm = station();
        let mut q = MessageQueue::new();
        let old = [0x13; 10];
        mm.client_mgr.try_register_client(MS, true).unwrap();
        mm.config.state_write().subscribers.register(MS);
        mm.config.state_write().subscribers.set_encrypted(MS, true);
        mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
        let mut request = registration(MS, None);
        if let SapMsgInner::LmmMleUnitdataInd(p) = &mut request.msg { p.encrypted = true; }
        mm.rx_u_location_update_demand(&mut q, request);
        let (res1, new_dck) = answer(&mm, &K);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
        let (pdu, receipt) = accept(&mut q);
        assert!(pdu.authentication_downlink.is_some_and(|a| a.r1), "the accept carries R1");
        if lost {
            receipt.mark_transmitted();
            mm.process_pending_ciphering();
            assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, old, "repeats still running: old DCK");
            receipt.mark_lost();
        } else {
            receipt.mark_discarded();
        }
        mm.process_pending_ciphering();
        let active = mm.config.state_read().sc3_dcks[&MS].0;
        if lost {
            assert_eq!(active, new_dck, "after the last repeat the new DCK is valid");
            assert!(!mm.pending_ciphering.contains_key(&MS));
            assert_eq!(mm.config.state_read().subscribers.encrypted(MS), Some(true));
        } else {
            assert_eq!(active, old, "never on air: old DCK stays");
        }
    }
}

/// Same rule for a standalone D-AUTHENTICATION RESULT with R1 (EN 300 392-7 clause 4.5.5.1).
#[test]
fn sc3_standalone_rekey_switches_after_the_last_repeat_of_the_result_without_ack() {
    let mut mm = station();
    let mut q = MessageQueue::new();
    let old = [0x99; 10];
    mm.config.state_write().sc3_dcks.insert(MS, CipherKey(old));
    mm.rx_u_authentication_demand(&mut q, MS, 0, UAuthenticationDemand { rand2: [0x42; 10], proprietary: None });
    let (res1, _) = answer(&mm, &K);
    mm.rx_u_authentication_result(&mut q, MS, 0, transmitted_ack(), UAuthenticationResult { r2: true, res1: Some(res1), proprietary: None });
    let receipt = mm.auth_ack_pending.get(&MS).unwrap().1.clone();
    receipt.mark_transmitted();
    mm.process_authentication_acks(&mut q);
    assert_eq!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, old);
    receipt.mark_lost();
    mm.process_authentication_acks(&mut q);
    assert_ne!(mm.config.state_read().sc3_dcks.get(&MS).unwrap().0, old);
    assert!(mm.auth_ack_pending.is_empty());
}

fn demand_update(issi: u32, location_update_type: LocationUpdateType, encrypted: bool) -> SapMsg {
    let pdu = ULocationUpdateDemand {
        location_update_type,
        request_to_append_la: false,
        cipher_control: true,
        ciphering_parameters: Some(CipheringParameters::class3(2).to_bits()),
        class_of_ms: None,
        energy_saving_mode: None,
        la_information: None,
        ssi: Some(issi as u64),
        address_extension: None,
        group_identity_location_demand: None,
        group_report_response: None,
        authentication_uplink: None,
        extended_capabilities: None,
        proprietary: None,
    };
    let mut message = registration(issi, None);
    if let SapMsgInner::LmmMleUnitdataInd(p) = &mut message.msg {
        p.sdu = BitBuffer::new_autoexpand(512);
        pdu.to_bitbuf(&mut p.sdu).unwrap();
        p.sdu.seek(0);
        p.encrypted = encrypted;
    }
    message
}

/// The answer to a presence check (demand location update) from a registered radio, encrypted
/// under the key it holds, is accepted without a new challenge until T351 has passed since the
/// last authentication: no re-key every presence check (EN 300 392-7 clause 4.4.2.0). Other
/// updates, clear ones, and the first one after T351 are still challenged.
#[test]
fn presence_check_answer_keeps_the_dck_until_the_periodic_interval() {
    let t351 = Duration::from_secs(3600);
    let cases = [
        // (type, encrypted, time since authentication, challenged)
        (LocationUpdateType::DemandLocationUpdating, true, Duration::from_secs(31), false),
        (LocationUpdateType::DemandLocationUpdating, true, Duration::from_secs(1800), false),
        (LocationUpdateType::DemandLocationUpdating, true, t351 + Duration::from_secs(1), true),
        (LocationUpdateType::DemandLocationUpdating, false, Duration::from_secs(31), true),
        (LocationUpdateType::RoamingLocationUpdating, true, Duration::from_secs(31), true),
        (LocationUpdateType::ItsiAttach, true, Duration::from_secs(31), true),
    ];
    for (lut, encrypted, age, challenged) in cases {
        let mut mm = station();
        assert_eq!(mm.config.config().cell.periodic_registration_secs as u64, t351.as_secs(), "example config T351");
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, registration(MS, None));
        let (res1, dck) = answer(&mm, &K);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
        let (_, receipt) = accept(&mut q);
        receipt.mark_transmitted(); receipt.mark_acknowledged();
        mm.process_pending_ciphering();
        assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, dck);
        mm.registration_authenticated.insert(MS, Instant::now() - age);
        mm.auth_passed.clear();

        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, demand_update(MS, lut, encrypted));
        assert_eq!(mm.auth_pending.contains_key(&MS), challenged, "{lut:?} encrypted={encrypted} age={age:?}");
        if !challenged {
            let (pdu, receipt) = accept(&mut q);
            assert!(pdu.authentication_downlink.is_some());
            receipt.mark_transmitted(); receipt.mark_acknowledged();
            mm.process_pending_ciphering();
            assert_eq!(mm.config.state_read().sc3_dcks[&MS].0, dck, "the DCK stays");
        }
    }
}

/// Class 1 cell that requires K (no air interface encryption).
fn sc1_station(mutual: bool) -> MmBs {
    let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
    cfg.security.authentication = AuthenticationMode::Required;
    cfg.security.mutual_authentication = mutual;
    cfg.security.subscribers = vec![SubscriberKey { issi: MS, k: K }];
    cfg.security.issi_whitelist.clear();
    cfg.security.whitelist_mode = tetra_config::bluestation::sec_security::WhitelistMode::Open;
    cfg.security.aie = None;
    MmBs::new(SharedConfig::from_parts(cfg, None), None, None)
}

fn sc1_registration(issi: u32, rand2: Option<[u8; 10]>) -> SapMsg {
    let pdu = ULocationUpdateDemand {
        location_update_type: LocationUpdateType::ItsiAttach,
        request_to_append_la: false,
        cipher_control: false,
        ciphering_parameters: None,
        class_of_ms: None,
        energy_saving_mode: None,
        la_information: None,
        ssi: Some(issi as u64),
        address_extension: None,
        group_identity_location_demand: None,
        group_report_response: None,
        authentication_uplink: rand2.map(|r| AuthenticationUplink { ck_request: false, rand2: Some(r) }),
        extended_capabilities: None,
        proprietary: None,
    };
    let mut message = registration(issi, None);
    if let SapMsgInner::LmmMleUnitdataInd(p) = &mut message.msg {
        p.sdu = BitBuffer::new_autoexpand(512);
        pdu.to_bitbuf(&mut p.sdu).unwrap();
        p.sdu.seek(0);
    }
    message
}

/// D-AUTHENTICATION sub-types (with R1 for a RESULT) the station queued, in order.
fn auth_pdus(queue: &mut MessageQueue) -> Vec<(AuthenticationSubType, Option<bool>)> {
    let mut all = Vec::new();
    while let Some(m) = queue.pop_front() { all.push(m); }
    let found = all.iter().filter_map(|m| {
        let SapMsgInner::LmmMleUnitdataReq(req) = &m.msg else { return None };
        let mut sdu = req.sdu.clone();
        sdu.seek(0);
        if sdu.read_field(4, "pdu_type").ok()? != tetra_pdus::mm::enums::mm_pdu_type_dl::MmPduTypeDl::DAuthentication.into_raw() { return None; }
        let sub = AuthenticationSubType::try_from(sdu.read_field(2, "sub_type").ok()?).ok()?;
        let r1 = (sub == AuthenticationSubType::Result).then(|| sdu.read_field(1, "r1").ok() == Some(1));
        Some((sub, r1))
    }).collect();
    for m in all { queue.push_back(m); }
    found
}

/// Class 1 with K: the authentication combined with the registration reports R1 in the
/// Authentication downlink of the accept (EN 300 392-7 clause A.7.1), as class 3 does, and no
/// separate D-AUTHENTICATION RESULT comes in between unless it carries RES2.
#[test]
fn sc1_registration_reports_r1_in_the_accept() {
    for ms_mutual in [false, true] {
        let mut mm = sc1_station(true);
        let mut q = MessageQueue::new();
        mm.rx_u_location_update_demand(&mut q, sc1_registration(MS, None));
        assert!(mm.auth_pending.contains_key(&MS), "challenged");
        q = MessageQueue::new();
        let (res1, _) = answer(&mm, &K);
        let rand2 = ms_mutual.then_some([0x31; 10]);
        mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2, proprietary: None });
        let results = auth_pdus(&mut q);
        if ms_mutual {
            assert_eq!(results, vec![(AuthenticationSubType::Result, Some(true))], "RESULT carries RES2");
        } else {
            assert!(results.is_empty(), "no separate RESULT: {results:?}");
        }
        let (pdu, _) = accept(&mut q);
        let auth = pdu.authentication_downlink.expect("R1 in the accept");
        assert!(auth.r1 && auth.cck.is_none() && !auth.tei_request);
    }
}

/// Class 1 with K, radio puts RAND2 into its registration (EN 300 392-7 Figure 4.27): the
/// station answers mutually even with `mutual_authentication = false`, verifies RES1 and accepts
/// with R1 in the Authentication downlink. One-way, the registration was dropped unanswered.
#[test]
fn sc1_registration_with_embedded_rand2_is_made_mutual_and_accepted() {
    for configured_mutual in [false, true] {
        let mut mm = sc1_station(configured_mutual);
        let mut q = MessageQueue::new();
        let rand2 = [0x19; 10];
        mm.rx_u_location_update_demand(&mut q, sc1_registration(MS, Some(rand2)));
        assert_eq!(auth_pdus(&mut q), vec![(AuthenticationSubType::Response, None)]);
        let pending = mm.auth_pending.get(&MS).expect("RAND1 sent: exchange made mutual");
        assert!(pending.held.is_some(), "the registration is kept");
        q = MessageQueue::new();
        let (res1, _) = answer(&mm, &K);
        mm.rx_u_authentication_result(&mut q, MS, 0, transmitted_ack(), UAuthenticationResult { r2: true, res1: Some(res1), proprietary: None });
        assert!(auth_pdus(&mut q).is_empty(), "R1 goes in the accept, not a separate RESULT");
        let (pdu, _) = accept(&mut q);
        assert!(pdu.authentication_downlink.is_some_and(|a| a.r1 && a.cck.is_none()));
        assert!(mm.config.state_read().subscribers.is_registered(MS));
    }
}

/// A wrong RES1 still gets a RESULT with R1 = false and no accept.
#[test]
fn sc1_wrong_res1_is_reported_and_not_accepted() {
    let mut mm = sc1_station(true);
    let mut q = MessageQueue::new();
    mm.rx_u_location_update_demand(&mut q, sc1_registration(MS, None));
    q = MessageQueue::new();
    let (res1, _) = answer(&mm, &[0x77; 16]);
    mm.rx_u_authentication_response(&mut q, MS, 0, UAuthenticationResponse { res1, rand2: None, proprietary: None });
    assert_eq!(auth_pdus(&mut q).first(), Some(&(AuthenticationSubType::Result, Some(false))));
    assert!(!mm.config.state_read().subscribers.is_registered(MS));
}
