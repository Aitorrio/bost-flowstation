use super::*;
use crate::net_telemetry::{
    channel::{TelemetrySource, telemetry_channel},
    events::McchSlotInfo,
};

fn station_config(enabled: bool, cell: u8) -> SharedConfig {
    let mut cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
    cfg.cell_id = tetra_core::CellId(cell);
    cfg.cell.secondary_carrier = Some(cfg.cell.main_carrier + 1);
    cfg.phy_io.soapysdr.as_mut().unwrap().fs = Some(600_000.0);
    cfg.telemetry = Some(
        tetra_config::bluestation::sec_telemetry::apply_telemetry_patch(
            toml::from_str(&format!("host='telemetry.example.net'\nport=443\nradio_state_snapshot={enabled}")).unwrap(),
        )
        .unwrap(),
    );
    SharedConfig::from_parts(cfg, None)
}

fn station(enabled: bool, cell: u8, sink: TelemetrySink) -> UmacBs {
    UmacBs::new(station_config(enabled, cell), Some(sink.for_cell(cell)))
}

fn next_snapshot(source: &TelemetrySource) -> Option<(u8, u64, Vec<McchSlotInfo>)> {
    while let Some(event) = source.try_recv() {
        if let TelemetryEvent::CellControlSnapshot {
            cell,
            generation,
            mcch_slots,
        } = event
        {
            return Some((cell, generation, mcch_slots));
        }
    }
    None
}

#[test]
fn control_snapshot_requires_opt_in_and_a_running_umac_tick_emits_it() {
    let (sink, source) = telemetry_channel();
    let mut disabled = station(false, 0, sink.clone());
    source.request_radio_snapshot();
    disabled.tick_start(&mut MessageQueue::new(), TdmaTime { h: 0, m: 1, f: 1, t: 1 });
    assert!(next_snapshot(&source).is_none());

    let mut enabled = station(true, 0, sink);
    enabled.tick_start(&mut MessageQueue::new(), TdmaTime { h: 0, m: 1, f: 1, t: 1 });
    let (cell, generation, slots) = next_snapshot(&source).unwrap();
    assert_eq!((cell, generation), (0, 1));
    assert_eq!(slots.len(), 1);
    assert_eq!((slots[0].carrier_num, slots[0].ts), (enabled.channel_scheduler.carrier_num(), 1));
}

#[test]
fn control_snapshot_follows_scheduler_roles_and_never_assumes_secondary_ts1_is_mcch() {
    let (sink, source) = telemetry_channel();
    let mut umac = station(true, 0, sink);
    let now = Instant::now();
    let primary_carrier = umac.channel_scheduler.carrier_num();
    let secondary_carrier = umac.secondary_channel_schedulers[0].carrier_num();
    umac.publish_control_snapshot(now);
    let (_, _, slots) = next_snapshot(&source).unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!((slots[0].carrier_num, slots[0].ts), (primary_carrier, 1));
    assert!(!slots.iter().any(|slot| slot.carrier_num == secondary_carrier));

    // The role comes from the live schedulers: changing only a scheduler changes the report.
    umac.channel_scheduler.set_downlink_mode(CarrierDownlinkMode::TrafficOnly);
    umac.publish_control_snapshot(now + Duration::from_secs(5));
    assert!(next_snapshot(&source).unwrap().2.is_empty());
    umac.secondary_channel_schedulers[0].set_downlink_mode(CarrierDownlinkMode::PrimaryMcch);
    umac.publish_control_snapshot(now + Duration::from_secs(10));
    let slots = next_snapshot(&source).unwrap().2;
    assert_eq!(slots.len(), 1);
    assert_eq!((slots[0].carrier_num, slots[0].ts), (secondary_carrier, 1));
}

#[test]
fn control_snapshot_reconnect_requests_reach_all_cells_and_periodic_reports_are_bounded() {
    let (sink, source) = telemetry_channel();
    let mut primary = station(true, 0, sink.clone());
    let mut other_cell = station(true, 1, sink);
    let now = Instant::now();
    primary.publish_control_snapshot(now);
    other_cell.publish_control_snapshot(now);
    while next_snapshot(&source).is_some() {}
    primary.publish_control_snapshot(now + Duration::from_millis(100));
    assert!(next_snapshot(&source).is_none());

    source.request_radio_snapshot();
    primary.publish_control_snapshot(now + Duration::from_millis(199));
    assert!(next_snapshot(&source).is_none());
    primary.publish_control_snapshot(now + Duration::from_millis(200));
    other_cell.publish_control_snapshot(now + Duration::from_millis(200));
    let a = next_snapshot(&source).unwrap();
    let b = next_snapshot(&source).unwrap();
    assert_eq!((a.0, a.1), (0, 1));
    assert_eq!((b.0, b.1), (1, 1));
    primary.publish_control_snapshot(now + Duration::from_millis(5199));
    assert!(next_snapshot(&source).is_none());
    primary.publish_control_snapshot(now + Duration::from_millis(5200));
    assert_eq!(next_snapshot(&source).unwrap().1, 1);
}

#[test]
fn control_snapshot_config_swap_honours_enabling_and_disabling_the_opt_in() {
    let (sink, source) = telemetry_channel();
    let mut umac = station(false, 0, sink);
    let now = Instant::now();
    source.request_radio_snapshot();
    umac.publish_control_snapshot(now);
    assert!(next_snapshot(&source).is_none());

    umac.set_config(station_config(true, 0));
    umac.publish_control_snapshot(now + Duration::from_secs(1));
    let (cell, generation, slots) = next_snapshot(&source).expect("enabling must reach the running UMAC owner");
    assert_eq!((cell, generation), (0, 1));
    assert_eq!(slots.len(), 1);

    umac.set_config(station_config(false, 0));
    source.request_radio_snapshot();
    umac.publish_control_snapshot(now + Duration::from_secs(10));
    assert!(next_snapshot(&source).is_none(), "disabling must stop control-role exports");

    umac.set_config(station_config(true, 0));
    umac.publish_control_snapshot(now + Duration::from_secs(11));
    assert_eq!(next_snapshot(&source).unwrap().1, 2);
}
