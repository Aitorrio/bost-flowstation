use super::*;
use crate::net_telemetry::{
    channel::{TelemetrySource, telemetry_channel},
    events::RadioStateInfo,
};

fn station(enabled: bool, cell: u8, sink: TelemetrySink) -> MmBs {
    let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
    cfg.cell_id = tetra_core::CellId(cell);
    cfg.telemetry = Some(
        tetra_config::bluestation::sec_telemetry::apply_telemetry_patch(
            toml::from_str(&format!("host='telemetry.example.net'\nport=443\nradio_state_snapshot={enabled}")).unwrap(),
        )
        .unwrap(),
    );
    MmBs::new(SharedConfig::from_parts(cfg, None), Some(sink.for_cell(cell)), None)
}

fn register(mm: &mut MmBs, issi: u32) {
    mm.client_mgr.try_register_client(issi, true).unwrap();
    mm.config.state_write().subscribers.register(issi);
}

fn next_snapshot(source: &TelemetrySource) -> Option<(u8, Vec<RadioStateInfo>)> {
    while let Some(event) = source.try_recv() {
        if let crate::net_telemetry::TelemetryEvent::RadioStateSnapshot { cell, radios, .. } = event {
            return Some((cell, radios));
        }
    }
    None
}

#[test]
fn radio_state_snapshot_is_opt_in_and_recovery_security_stays_unknown() {
    let (sink, source) = telemetry_channel();
    let mut disabled = station(false, 0, sink.clone());
    register(&mut disabled, 100);
    source.request_radio_snapshot();
    disabled.publish_radio_state_snapshot(Instant::now());
    assert!(next_snapshot(&source).is_none());

    let mut mm = station(true, 0, sink);
    register(&mut mm, 100);
    mm.auth_passed.insert(100, Instant::now()); // Gate cache must not become authentication proof.
    mm.publish_radio_state_snapshot(Instant::now());
    let (_, radios) = next_snapshot(&source).unwrap();
    assert_eq!(radios.len(), 1);
    assert_eq!(radios[0].registration_encrypted, None);
    assert_eq!(radios[0].authenticated, None);
    assert_eq!(radios[0].rssi_dbfs, None);
}

#[test]
fn radio_state_snapshot_reports_granted_energy_known_ciphering_and_relative_age() {
    let (sink, source) = telemetry_channel();
    let mut mm = station(true, 0, sink);
    register(&mut mm, 200);
    register(&mut mm, 100);
    mm.client_mgr.set_client_energy_saving_mode(100, EnergySavingMode::Eg1).unwrap();
    mm.client_mgr.set_client_ciphering(100, None).unwrap();
    mm.config.state_write().subscribers.set_encrypted(100, false);
    let cipher = tetra_pdus::mm::fields::ciphering_parameters::CipheringParameters::class2(2, 3);
    mm.client_mgr.set_client_ciphering(200, Some(cipher)).unwrap();
    mm.config.state_write().subscribers.set_encrypted(200, true);
    mm.client_mgr.update_client_rssi(100, -33.5);
    let now = Instant::now();
    mm.publish_radio_state_snapshot(now);
    let (_, first) = next_snapshot(&source).unwrap();
    assert_eq!(first.iter().map(|r| r.issi).collect::<Vec<_>>(), vec![100, 200]);
    assert_eq!(first[0].energy_saving_mode, 1);
    assert_eq!(first[0].rssi_dbfs, Some(-33.5));
    assert_eq!(first[0].registration_encrypted, Some(false));
    assert_eq!(first[1].registration_encrypted, Some(true));
    mm.publish_radio_state_snapshot(now + Duration::from_secs(5));
    let (_, later) = next_snapshot(&source).unwrap();
    assert_eq!(later[0].last_uplink_age_ms - first[0].last_uplink_age_ms, 5000);
}

#[test]
fn radio_state_snapshot_omits_deregistered_detached_and_nonfinite_signal() {
    let (sink, source) = telemetry_channel();
    let mut mm = station(true, 0, sink);
    for issi in [100, 200, 300] {
        register(&mut mm, issi);
    }
    mm.client_mgr.set_client_state(200, MmClientState::Detached).unwrap();
    mm.config.state_write().subscribers.deregister(300);
    mm.client_mgr.update_client_rssi(100, f32::NEG_INFINITY);
    let now = Instant::now();
    mm.publish_radio_state_snapshot(now);
    let (_, radios) = next_snapshot(&source).unwrap();
    assert_eq!(radios.len(), 1);
    assert_eq!(radios[0].issi, 100);
    assert_eq!(radios[0].rssi_dbfs, None);
    mm.client_mgr.remove_client(100);
    mm.config.state_write().subscribers.deregister(100);
    mm.publish_radio_state_snapshot(now + Duration::from_secs(5));
    assert!(next_snapshot(&source).unwrap().1.is_empty());
}

#[test]
fn radio_state_snapshot_registration_without_rssi_refreshes_contact_but_local_timer_reset_does_not() {
    let (sink, source) = telemetry_channel();
    let mut mm = station(true, 0, sink);
    register(&mut mm, 100);
    let now = Instant::now();
    mm.publish_radio_state_snapshot(now);
    let first_age = next_snapshot(&source).unwrap().1[0].last_uplink_age_ms;
    mm.client_mgr.reset_registration_timer_at(100, now + Duration::from_secs(5));
    mm.publish_radio_state_snapshot(now + Duration::from_secs(5));
    assert_eq!(next_snapshot(&source).unwrap().1[0].last_uplink_age_ms, first_age + 5000);
    // This is the explicit contact hook used after an accepted location update, independent of RSSI.
    let received_at = now + Duration::from_secs(6);
    mm.client_mgr.record_registration_uplink(100, received_at);
    mm.radio_snapshot_dirty = true;
    mm.publish_radio_state_snapshot(received_at);
    let radio = &next_snapshot(&source).unwrap().1[0];
    assert_eq!(radio.last_uplink_age_ms, 0);
    assert_eq!(radio.rssi_dbfs, None);
}

#[test]
fn radio_state_snapshot_reconnect_request_reaches_each_cell_without_waiting_five_seconds() {
    let (sink, source) = telemetry_channel();
    let mut primary = station(true, 0, sink.clone());
    let mut secondary = station(true, 1, sink);
    register(&mut primary, 100);
    register(&mut secondary, 200);
    let now = Instant::now();
    primary.publish_radio_state_snapshot(now);
    secondary.publish_radio_state_snapshot(now);
    while next_snapshot(&source).is_some() {}
    source.request_radio_snapshot();
    primary.publish_radio_state_snapshot(now + Duration::from_millis(199));
    assert!(next_snapshot(&source).is_none());
    primary.publish_radio_state_snapshot(now + Duration::from_millis(200));
    secondary.publish_radio_state_snapshot(now + Duration::from_millis(200));
    let a = next_snapshot(&source).unwrap();
    let b = next_snapshot(&source).unwrap();
    assert_eq!((a.0, a.1[0].issi), (0, 100));
    assert_eq!((b.0, b.1[0].issi), (1, 200));
}

#[test]
fn radio_state_snapshot_clears_the_previous_cell_promptly_after_handover() {
    let (sink, source) = telemetry_channel();
    let mut previous = station(true, 1, sink);
    register(&mut previous, 100);
    let now = Instant::now();
    previous.publish_radio_state_snapshot(now);
    assert_eq!(next_snapshot(&source).unwrap().1[0].issi, 100);

    let mut queue = MessageQueue::new();
    previous.rx_prim(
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
    previous.publish_radio_state_snapshot(now + Duration::from_millis(199));
    assert!(next_snapshot(&source).is_none());
    previous.publish_radio_state_snapshot(now + Duration::from_millis(200));
    let (cell, radios) = next_snapshot(&source).unwrap();
    assert_eq!(cell, 1);
    assert!(radios.is_empty());
}
