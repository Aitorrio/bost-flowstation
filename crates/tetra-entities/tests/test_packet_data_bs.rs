//! Packet data over the air: radios open the WAP status page of a station that is made of the real
//! UMAC, LLC, MLE and SNDCP. The radios are modelled in `packet_radio`.

mod common;
mod packet_radio;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::ComponentTest;
use packet_radio::{Browser, Burst, Habits, MCCH, Radio, Rng, Segments};
use tetra_config::bluestation::sec_brew::{CfgBrewDto, apply_brew_patch};
use tetra_config::bluestation::{CfgWapIp, CfgWapPage, RadioClass, StackMode};
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, Layer2Service, SsiType, TetraAddress, Direction, PhyBlockNum, Sap, TdmaTime, TimeslotOwner};
use tetra_entities::sndcp::sndcp_bs::Sndcp;
use tetra_entities::umac::umac_bs::UmacBs;
use tetra_saps::control::call_control::{CallControl, Circuit, CircuitDlMediaSource};
use tetra_saps::control::enums::circuit_mode_type::CircuitModeType;
use tetra_saps::lcmc::LcmcMleUnitdataReq;
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::lcmc::enums::ul_dl_assignment::UlDlAssignment;
use tetra_saps::lcmc::fields::chan_alloc_req::CmceChanAllocReq;
use tetra_saps::sapmsg::{SapMsg, SapMsgInner};
use tetra_saps::tmv::enums::logical_chans::LogicalChannel;
use tetra_saps::tmv::{TmvUnitdataInd, TmvUnitdataReqSlot};

const MAIN_CARRIER: u16 = 1521;
const PDCH_TS: u8 = 4;
const GROUP: u32 = 9;
/// In timeslots
const SECOND: u32 = 71;

/// A station with the WAP gateway switched on, and the air around it
struct Cell {
    test: ComponentTest,
    /// Downlink time of the next tick
    now: TdmaTime,
    /// Downlink slots that are built but not yet over
    on_air: Vec<TmvUnitdataReqSlot>,
    rng: Rng,
    /// Share of the slots that are lost on the way, in percent
    loss: u32,
    radios: Vec<Radio>,
    packet_channel_in_use: bool,
}

impl Cell {
    fn new(seed: u64, loss: u32, radios: Vec<Radio>) -> Self {
        Cell::with_timeslots(1, seed, loss, radios)
    }

    /// A station that offers packet data channels with up to so many timeslots
    fn with_timeslots(timeslots: u8, seed: u64, loss: u32, radios: Vec<Radio>) -> Self {
        let mut config = ComponentTest::get_default_test_config(StackMode::Bs);
        config.cell.wap_ip = Some(CfgWapIp {
            enabled: true,
            address: [10, 0, 0, 1],
            port: 9200,
            response_ttl: 32,
            max_request_payload_bytes: 1024,
            timeslots,
        });
        let now = TdmaTime { h: 0, m: 1, f: 1, t: 1 };
        let mut test = ComponentTest::from_config(config, Some(now));
        // The MM entity knows the class of MS from the registration
        for radio in &radios {
            let class = RadioClass {
                multislot: radio.habits.timeslots > 1,
                ..RadioClass::default()
            };
            test.config.state_write().radio_classes.insert(radio.issi, class);
            if let Some(gssi) = radio.group() {
                let mut state = test.config.state_write();
                state.subscribers.register(radio.issi);
                state.subscribers.affiliate(radio.issi, gssi);
            }
        }
        test.populate_entities(
            vec![TetraEntity::Umac, TetraEntity::Llc, TetraEntity::Mle, TetraEntity::Sndcp],
            vec![TetraEntity::Lmac, TetraEntity::Mm, TetraEntity::Cmce],
        );
        Cell {
            test,
            now,
            on_air: Vec::new(),
            rng: Rng::new(seed),
            loss,
            radios,
            packet_channel_in_use: false,
        }
    }

    fn umac(&mut self) -> &mut UmacBs {
        self.test
            .router
            .get_entity(TetraEntity::Umac)
            .and_then(|umac| umac.as_any_mut().downcast_mut::<UmacBs>())
            .expect("the station has a UMAC")
    }

    fn tick(&mut self) {
        // The uplink slot that arrives in this tick began two slots ago. Until then a radio has heard
        // the downlink slots up to the one with the same number.
        let uplink = self.now.add_timeslots(-2);
        let (heard, on_air) = std::mem::take(&mut self.on_air)
            .into_iter()
            .partition(|slot| slot.ts.diff(uplink) <= 0);
        self.on_air = on_air;
        for slot in heard as Vec<TmvUnitdataReqSlot> {
            for radio in &mut self.radios {
                let lost = self.rng.percent(self.loss);
                radio.downlink(slot.ts, (!lost).then_some(&slot));
            }
        }

        let bursts: Vec<Burst> = self.radios.iter_mut().filter_map(|radio| radio.uplink(uplink)).collect();
        for (i, burst) in bursts.iter().enumerate() {
            let collides =
                |other: &Burst| burst.block == other.block || burst.block == PhyBlockNum::Both || other.block == PhyBlockNum::Both;
            let collision = bursts.iter().enumerate().any(|(j, other)| i != j && collides(other));
            // On a packet channel a granted slot is marked as reserved
            assert!(
                !(collision && burst.reserved && uplink.t != MCCH),
                "somebody else sends in a granted slot at {uplink}"
            );
            // The lower MAC of the station keeps blocks with a wrong checksum to itself
            if collision || self.rng.percent(self.loss) {
                continue;
            }
            self.test.submit_message(SapMsg {
                sap: Sap::TmvSap,
                src: TetraEntity::Lmac,
                dest: TetraEntity::Umac,
                msg: SapMsgInner::TmvUnitdataInd(TmvUnitdataInd {
                    carrier_num: MAIN_CARRIER,
                    pdu: BitBuffer::from_bitstr(&burst.bits),
                    block_num: burst.block,
                    logical_channel: if burst.block == PhyBlockNum::Both {
                        LogicalChannel::SchF
                    } else {
                        LogicalChannel::SchHu
                    },
                    crc_pass: true,
                    scrambling_code: 864282631,
                    rssi_dbfs: -40.0,
                }),
            });
        }

        self.test.run_stack(Some(1));
        self.wait_for_web();
        self.now = self.now.add_timeslots(1);
        self.packet_channel_in_use = self.umac().channel_scheduler.is_pdch(PDCH_TS);
        for msg in self.test.dump_sinks() {
            match msg.msg {
                SapMsgInner::TmvUnitdataReq(slot) => self.on_air.push(slot),
                SapMsgInner::TmvUnitdataReqSlots(slots) => self.on_air.extend(slots.slots),
                _ => {}
            }
        }
    }

    /// Runs until `done`, at most `seconds`
    fn run_until(&mut self, seconds: u32, done: impl Fn(&Cell) -> bool) {
        for _ in 0..seconds * SECOND {
            if done(self) {
                return;
            }
            self.tick();
        }
        let pages: Vec<_> = self.radios.iter().map(|radio| (radio.issi, radio.browser.pages.len())).collect();
        panic!("not done after {seconds} s, pages: {pages:?}");
    }

    fn run_for(&mut self, timeslots: u32) {
        for _ in 0..timeslots {
            self.tick();
        }
    }

    fn call_control(&mut self, control: CallControl) {
        self.test.submit_message(SapMsg {
            sap: Sap::Control,
            src: TetraEntity::Cmce,
            dest: TetraEntity::Umac,
            msg: SapMsgInner::CmceCallControl(control),
        });
    }

    /// CMCE reserves a timeslot and opens a circuit there
    fn start_call(&mut self, ts: u8) {
        self.test
            .config
            .state_write()
            .timeslot_alloc
            .reserve(TimeslotOwner::Cmce, ts)
            .unwrap();
        self.call_control(CallControl::Open(Circuit {
            direction: Direction::Both,
            carrier_num: MAIN_CARRIER,
            ts,
            peer_carrier_num: None,
            peer_ts: None,
            usage: 2 + ts,
            circuit_mode: CircuitModeType::TchS,
            speech_service: Some(0),
            etee_encrypted: false,
            dl_media_source: CircuitDlMediaSource::SwMI,
        }));
    }

    /// CMCE sends the D-SETUP of a group call, or repeats it. What is in it matters only to CMCE.
    fn announce_call(&mut self, gssi: u32, ts: u8) {
        let mut timeslots = [false; 4];
        timeslots[ts as usize - 1] = true;
        self.test.submit_message(SapMsg {
            sap: Sap::LcmcSap,
            src: TetraEntity::Cmce,
            dest: TetraEntity::Mle,
            msg: SapMsgInner::LcmcMleUnitdataReq(LcmcMleUnitdataReq {
                sdu: BitBuffer::from_bitstr(&"0011101".repeat(14)),
                handle: 0,
                endpoint_id: 0,
                link_id: 0,
                layer2service: Layer2Service::Unacknowledged,
                pdu_prio: 0,
                layer2_qos: 0,
                stealing_permission: false,
                stealing_repeats_flag: false,
                chan_alloc: Some(CmceChanAllocReq {
                    usage: Some(2 + ts),
                    alloc_type: ChanAllocType::Replace,
                    carrier: Some(MAIN_CARRIER),
                    timeslots,
                    ul_dl_assigned: UlDlAssignment::Both,
                    cell_change: false,
                }),
                main_address: TetraAddress::new(gssi, SsiType::Gssi),
                tx_reporter: None,
            }),
        });
    }

    fn end_call(&mut self, ts: u8) {
        self.test
            .config
            .state_write()
            .timeslot_alloc
            .release(TimeslotOwner::Cmce, ts)
            .unwrap();
        self.call_control(CallControl::CloseSlot {
            direction: Direction::Both,
            carrier_num: MAIN_CARRIER,
            ts,
        });
    }

    /// A web page is being loaded, which takes real time. 1 ms of it is one timeslot then.
    fn wait_for_web(&mut self) {
        let sndcp = self.test.router.get_entity(TetraEntity::Sndcp);
        let sndcp = sndcp.and_then(|sndcp| sndcp.as_any_mut().downcast_mut::<Sndcp>());
        if sndcp.expect("the station has an SNDCP").is_loading() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn all_pages_arrived(&self) -> bool {
        self.radios.iter().all(|radio| radio.browser.is_done())
    }

    /// The station marks the timeslot as an assigned control channel
    fn packet_channel_in_use(&self) -> bool {
        self.packet_channel_in_use
    }
}

fn check_pages(browser: &Browser, wanted: usize) {
    assert_eq!(browser.pages.len(), wanted);
    for page in &browser.pages {
        let page = std::str::from_utf8(page).expect("a page is text");
        assert!(
            page.contains("FlowStation") && page.trim_end().ends_with('>'),
            "the whole page: {page}"
        );
    }
}

/// Collects the warnings of the station, which go to its operator as messages
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    /// Runs `test` and checks that the station has not warned of anything
    fn none_in(test: impl FnOnce()) {
        let warnings = Warnings::default();
        tracing::subscriber::with_default(warnings.clone(), test);
        assert_eq!(*warnings.0.lock().unwrap(), Vec::<String>::new());
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }

    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 += &format!("{field}: {value:?} ");
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn radio_as_in_the_field_log_opens_the_status_page() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        cell.run_until(5, Cell::all_pages_arrived);
        check_pages(&cell.radios[0].browser, 1);
        assert_eq!(cell.radios[0].timeslot(), PDCH_TS);

        // About 8 s later the station sends it back to common control and gives the channel up
        cell.run_until(10, |cell| cell.radios[0].timeslot() == MCCH);
        assert_eq!(cell.radios[0].times_lost, 0, "it stays as long as the station wants");
        cell.run_until(1, |cell| !cell.packet_channel_in_use());

        // The next page needs a new channel, but no new PDP context
        cell.radios[0].browser.open(1);
        cell.run_until(5, Cell::all_pages_arrived);
        check_pages(&cell.radios[0].browser, 2);
        assert_eq!(cell.radios[0].times_on_channel, 2);
        assert_eq!(cell.radios[0].browser.failures, 0);
    });
}

/// Radios that leave their address to the station each get their own, and use it.
#[test]
fn every_radio_has_an_address_of_its_own() {
    let radios = (0..3).map(|i| Radio::new(2320972 + i, Habits::field(), 1, i as u64)).collect();
    let mut cell = Cell::new(1, 0, radios);
    cell.run_until(30, Cell::all_pages_arrived);
    let addresses: Vec<_> = cell.radios.iter().map(|radio| radio.browser.address).collect();
    assert_eq!(addresses, [[10, 35, 106, 76], [10, 35, 106, 77], [10, 35, 106, 78]]);
    for radio in &cell.radios {
        check_pages(&radio.browser, 1);
        assert_eq!(radio.refused, None);
    }
}

/// Two radios that are set up with the same address: the second one is told so (clause 28.3.3.0,
/// activation reject cause "Static address in use"), the first one works.
#[test]
fn radio_with_the_address_of_another_radio_is_turned_down() {
    let address = [192, 168, 1, 50];
    let first = Radio::new(2320972, Habits::field(), 1, 1).with_address(address);
    let second = Radio::new(2320973, Habits::field(), 1, 2).with_address(address).later(90);
    let mut cell = Cell::new(1, 0, vec![first, second]);
    cell.run_until(30, |cell| cell.radios[0].browser.is_done() && cell.radios[1].refused.is_some());
    check_pages(&cell.radios[0].browser, 1);
    assert_eq!(cell.radios[0].browser.address, address);
    assert_eq!(cell.radios[1].refused, Some(9));
    assert!(cell.radios[1].browser.pages.is_empty());
}

#[test]
fn pages_arrive_on_a_bad_channel() {
    for seed in 0..12 {
        let mut rng = Rng::new(seed);
        let radios = (0..2)
            .map(|i| Radio::new(2320972 + i, Habits::random(&mut rng), 2, seed * 10 + i as u64))
            .collect();
        let mut cell = Cell::new(seed, 20, radios);
        cell.run_until(300, Cell::all_pages_arrived);
        for radio in &cell.radios {
            check_pages(&radio.browser, 2);
        }
        cell.run_until(60, |cell| {
            !cell.packet_channel_in_use() && cell.radios.iter().all(|radio| radio.timeslot() == MCCH)
        });
    }
}

#[test]
fn radios_share_the_packet_channel() {
    let mut rng = Rng::new(3);
    let radios = (0..6)
        .map(|i| Radio::new(2320972 + i, Habits::random(&mut rng), 2, i as u64).later(rng.below(90)))
        .collect();
    let mut cell = Cell::new(3, 2, radios);
    cell.run_until(60, Cell::all_pages_arrived);
    for radio in &cell.radios {
        check_pages(&radio.browser, 2);
        assert_eq!(radio.browser.failures, 0);
    }
}

#[test]
fn call_takes_the_packet_channel_during_a_transfer() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(5, 0, vec![Radio::new(2320972, Habits::field(), 1, 5)]);
        cell.run_until(5, |cell| cell.radios[0].timeslot() == PDCH_TS);
        // The segments of the page are on their way now
        cell.run_for(SECOND);
        assert!(!cell.all_pages_arrived());

        cell.start_call(PDCH_TS);
        cell.run_until(1, |cell| cell.radios[0].timeslot() == MCCH);
        // It asks for the packet channel again and is not sent into the call
        for _ in 0..5 * SECOND {
            cell.tick();
            assert!(cell.radios[0].timeslot() == MCCH && !cell.packet_channel_in_use());
        }
        assert!(cell.radios[0].rejections > 0);

        cell.end_call(PDCH_TS);
        cell.run_until(30, Cell::all_pages_arrived);
        check_pages(&cell.radios[0].browser, 1);
    });
}

fn time_for_pages(timeslots: u8, pages: usize) -> (i32, Cell) {
    let mut cell = Cell::with_timeslots(timeslots, 7, 0, vec![Radio::new(2320972, Habits::multi_slot(), pages, 7)]);
    let start = cell.now;
    cell.run_until(60, Cell::all_pages_arrived);
    check_pages(&cell.radios[0].browser, pages);
    (cell.now.diff(start), cell)
}

/// A radio that asks for four timeslots gets as many as the station offers, and its pages sooner.
#[test]
fn pages_come_faster_on_several_timeslots() {
    Warnings::none_in(|| {
        let times = [1, 2, 3].map(|offered| {
            let (time, cell) = time_for_pages(offered, 4);
            let radio = &cell.radios[0];
            assert_eq!(radio.widest, offered as usize);
            assert_eq!((radio.times_on_channel, radio.times_lost, radio.browser.failures), (1, 0, 0));
            time
        });
        println!("timeslots until 4 pages have arrived: {times:?}");
        assert!(times[1] < times[0] * 85 / 100 && times[2] < times[1], "{times:?}");
    });
}

/// The same for a page of 7 500 letters, where the segments of the pages take most of the time
#[test]
fn long_page_comes_much_faster_on_several_timeslots() {
    let times = [1, 2, 3].map(|offered| {
        let radio = Radio::new(2320972, Habits::multi_slot(), 1, 1);
        let cell = Cell::with_timeslots(offered, 1, 0, vec![radio]);
        let start = cell.now;
        let cell = open_long_page_on(cell, |_| {}, 60);
        assert_eq!(text_of_parts(&cell.radios[0].browser), whole_text());
        cell.now.diff(start)
    });
    println!("timeslots until the long page has arrived: {times:?}");
    assert!(times[1] < times[0] * 75 / 100 && times[2] < times[1], "{times:?}");
}

/// A radio whose class of MS does not name multi-slot channels gets one timeslot, whatever is offered.
#[test]
fn radio_without_multi_slot_stays_on_one_timeslot() {
    let mut cell = Cell::with_timeslots(3, 1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
    cell.run_until(5, Cell::all_pages_arrived);
    assert_eq!((cell.radios[0].widest, cell.radios[0].timeslot()), (1, PDCH_TS));
}

/// Calls take the timeslots of a packet channel one after the other. The radio goes on with what is
/// left and does not lose the channel before the last one is gone.
#[test]
fn calls_make_the_packet_channel_narrower() {
    Warnings::none_in(|| {
        let mut longest = 0;
        for wait in 0..40 {
            let mut cell = Cell::with_timeslots(3, 5, 0, vec![Radio::new(2320972, Habits::multi_slot(), 6, 5)]);
            cell.run_until(5, |cell| cell.radios[0].width() == 3);
            cell.run_for(SECOND + wait);
            for (ts, left) in [(2, 2), (3, 1)] {
                assert!(!cell.all_pages_arrived());
                cell.start_call(ts);
                let start = cell.now;
                cell.run_until(1, |cell| cell.radios[0].width() == left);
                longest = longest.max(cell.now.diff(start));
                assert_eq!(cell.radios[0].timeslot(), PDCH_TS);
                cell.run_for(SECOND);
            }
            assert_eq!(cell.radios[0].times_lost, 0);
            cell.start_call(4);
            cell.run_until(1, |cell| cell.radios[0].timeslot() == MCCH);
            for ts in 2..=4 {
                cell.end_call(ts);
            }
            cell.run_until(60, Cell::all_pages_arrived);
            check_pages(&cell.radios[0].browser, 6);
        }
        // The radio hears of it at the latest once it has sent what it was granted before
        println!("timeslots until the radio has left the slot of a call: {longest}");
        assert!(longest <= 5 * 4, "{longest} timeslots");
    });
}

/// A radio that loads a page is on the packet channel and does not hear the MCCH. A call of its group
/// is offered there, it goes to the call, and comes back for the rest of its pages.
#[test]
fn radio_hears_a_group_call_while_it_loads_pages() {
    Warnings::none_in(|| {
        for timeslots in [1, 3] {
            let mut longest = 0;
            for wait in 0..40 {
                let habits = Habits {
                    timeslots,
                    ..Habits::field()
                };
                let radios = vec![
                    Radio::new(2320972, habits.clone(), 6, 5).with_group(GROUP),
                    Radio::new(2320973, habits, 3, 6).with_group(GROUP + 1),
                ];
                let mut cell = Cell::with_timeslots(timeslots, 5, 0, radios);
                cell.run_until(10, |cell| cell.radios.iter().all(|radio| radio.timeslot() == PDCH_TS));
                cell.run_for(SECOND / 2 + wait);
                assert_eq!(cell.radios[0].timeslot(), PDCH_TS);

                cell.start_call(2);
                let start = cell.now;
                cell.announce_call(GROUP, 2);
                // CMCE sends it again after 0.1 s. A radio that sends a random access misses one of them.
                cell.run_for(8);
                cell.announce_call(GROUP, 2);
                cell.run_until(2, |cell| cell.radios[0].in_call == Some(2));
                longest = longest.max(cell.now.diff(start));
                cell.run_for(8 * SECOND);
                assert_eq!(cell.radios[1].in_call, None, "another group");

                cell.end_call(2);
                let now = cell.now;
                cell.radios[0].leave_call(now);
                cell.run_until(60, Cell::all_pages_arrived);
                check_pages(&cell.radios[0].browser, 6);
                check_pages(&cell.radios[1].browser, 3);
            }
            println!("timeslots until the radio is in the call, {timeslots} for packet data: {longest}");
            assert!(longest <= 8 * 4, "{longest} timeslots");
        }
    });
}

/// In its hangtime a call has nothing to hear, and does not take a radio from its page.
#[test]
fn hangtime_of_a_group_call_leaves_the_radio_on_the_packet_channel() {
    let mut cell = Cell::new(5, 0, vec![Radio::new(2320972, Habits::field(), 4, 5).with_group(GROUP)]);
    cell.start_call(2);
    cell.run_for(1);
    cell.umac().channel_scheduler.set_hangtime(2, true);
    cell.run_until(5, |cell| cell.radios[0].timeslot() == PDCH_TS);
    cell.announce_call(GROUP, 2);
    cell.run_until(30, Cell::all_pages_arrived);
    assert_eq!((cell.radios[0].in_call, cell.radios[0].times_on_channel), (None, 1));
}

/// A call of its group comes while the radio waits for the packet channel. It goes to the call and never
/// acknowledges the answer, which is no fault. Without a call it is one.
#[test]
fn call_instead_of_the_packet_channel_is_no_warning() {
    for called in [true, false] {
        let warnings = Warnings::default();
        tracing::subscriber::with_default(warnings.clone(), || {
            let mut cell = Cell::new(5, 0, vec![Radio::new(2320972, Habits::field(), 1, 5).with_group(GROUP)]);
            // The answer is on its way, and the radio does not hear it any more
            cell.run_until(5, Cell::packet_channel_in_use);
            assert_eq!(cell.radios[0].timeslot(), MCCH);
            cell.radios[0].in_call = Some(2);
            cell.start_call(2);
            for _ in 0..4 {
                if called {
                    cell.announce_call(GROUP, 2);
                }
                cell.run_for(5 * SECOND);
            }
            cell.end_call(2);
            let now = cell.now;
            cell.radios[0].leave_call(now);
            cell.run_until(60, Cell::all_pages_arrived);
        });
        let warnings = warnings.0.lock().unwrap();
        assert_eq!(warnings.is_empty(), called, "{warnings:?}");
    }
}

/// A call that is there already keeps its timeslot: the channel only gets what is free.
#[test]
fn packet_channel_leaves_out_the_timeslots_of_calls() {
    let mut cell = Cell::with_timeslots(3, 5, 0, vec![Radio::new(2320972, Habits::multi_slot(), 2, 5)]);
    cell.start_call(2);
    cell.run_until(30, Cell::all_pages_arrived);
    assert_eq!((cell.radios[0].widest, cell.radios[0].times_lost), (2, 0));
}

/// Radios with one and with several timeslots share the channel on a bad connection while calls come
/// and go.
#[test]
fn radios_and_calls_share_several_timeslots() {
    for seed in 0..16 {
        let mut rng = Rng::new(seed);
        let radios = (0..5)
            .map(|i| {
                let timeslots = [1, 2, 4][rng.below(3) as usize];
                let habits = Habits {
                    timeslots,
                    ..Habits::random(&mut rng)
                };
                Radio::new(2320972 + i, habits, 2, seed * 10 + i as u64).later(rng.below(90))
            })
            .collect();
        let loss = [0, 2, 10][seed as usize % 3];
        let mut cell = Cell::with_timeslots(2 + (seed % 2) as u8, seed, loss, radios);
        // As CMCE does, a call takes the lowest free timeslot
        let mut calls: Vec<u8> = Vec::new();
        let mut seconds = 0;
        while !cell.all_pages_arrived() {
            assert!(seconds < 300, "not done after 5 minutes, seed {seed}");
            seconds += 1;
            match rng.below(6) {
                0 => {
                    if let Some(ts) = (2..=4).find(|ts| !calls.contains(ts)) {
                        cell.start_call(ts);
                        calls.push(ts);
                    }
                }
                1 | 2 if !calls.is_empty() => cell.end_call(calls.swap_remove(rng.below(calls.len() as u32) as usize)),
                _ => {}
            }
            cell.run_for(SECOND - 6 + rng.below(12));
        }
        for radio in &cell.radios {
            check_pages(&radio.browser, 2);
        }
        for ts in calls {
            cell.end_call(ts);
        }
        cell.run_until(60, |cell| {
            !cell.packet_channel_in_use() && cell.radios.iter().all(|radio| radio.timeslot() == MCCH)
        });
    }
}

#[test]
fn radio_that_disappears_does_not_keep_the_packet_channel() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(6, 0, vec![Radio::new(2320972, Habits::field(), 1, 6)]);
        cell.run_until(5, |cell| cell.radios[0].timeslot() == PDCH_TS);
        cell.run_for(SECOND);
        assert!(!cell.all_pages_arrived());

        cell.radios.clear();
        assert!(cell.packet_channel_in_use());
        cell.run_until(30, |cell| !cell.packet_channel_in_use());
    });
}

/// 25 radios open three pages each and keep going from one station to another meanwhile, without a word
/// to the one they leave
#[test]
fn radios_roam_between_ten_stations() {
    roam_between_ten_stations(1);
}

/// The same with stations that offer three timeslots, and radios of all kinds
#[test]
fn radios_roam_between_ten_stations_with_several_timeslots() {
    roam_between_ten_stations(3);
}

fn roam_between_ten_stations(offered: u8) {
    const PAGES: usize = 3;
    let mut rng = Rng::new(8);
    let mut cells: Vec<Cell> = (0..10).map(|seed| Cell::with_timeslots(offered, seed, 3, Vec::new())).collect();
    for i in 0..25 {
        let timeslots = if offered == 1 { 1 } else { [1, 2, 4][i as usize % 3] };
        let habits = Habits {
            timeslots,
            ..Habits::random(&mut rng)
        };
        for cell in &cells {
            let class = RadioClass {
                multislot: timeslots > 1,
                ..RadioClass::default()
            };
            cell.test.config.state_write().radio_classes.insert(2320972 + i, class);
        }
        let radio = Radio::new(2320972 + i, habits, PAGES, i as u64).later(rng.below(360));
        cells[rng.below(10) as usize].radios.push(radio);
    }

    let mut seconds = 0;
    let mut moves = 0;
    while !cells.iter().all(Cell::all_pages_arrived) {
        assert!(seconds < 600, "not done after 10 minutes");
        seconds += 1;
        let (from, to) = (rng.below(10) as usize, rng.below(10) as usize);
        if from != to && !cells[from].radios.is_empty() {
            let i = rng.below(cells[from].radios.len() as u32) as usize;
            let mut radio = cells[from].radios.remove(i);
            radio.change_cell(cells[from].now, 18 + rng.below(36));
            cells[to].radios.push(radio);
            moves += 1;
        }
        for cell in &mut cells {
            cell.run_for(SECOND);
        }
    }
    assert!(moves >= 25);
    let radios: Vec<_> = cells.iter().flat_map(|cell| &cell.radios).collect();
    assert_eq!(radios.len(), 25);
    for radio in radios {
        check_pages(&radio.browser, PAGES);
    }

    // In the end every station has its timeslot back
    for cell in &mut cells {
        cell.run_until(60, |cell| {
            !cell.packet_channel_in_use() && cell.radios.iter().all(|radio| radio.timeslot() == MCCH)
        });
    }
}

/// A web site with two pages, which takes `delay` for an answer. Returns its address.
fn web_site(delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 1024];
            let length = stream.read(&mut head).unwrap();
            std::thread::sleep(delay);
            let body = if head[..length].starts_with(b"GET /wetter ") {
                "<html><body><h1>Wetter</h1><p>Sonnig, 25 Grad</p></body></html>".to_string()
            } else {
                format!("<html><body><h1>Verein</h1><a href=wetter>Wetter</a><p>{}</p></body></html>", "Funk ".repeat(200))
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    address
}

/// A web site with a search form, and one that takes a note with POST. Returns its address.
fn web_site_with_forms() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut request, mut octet) = (Vec::new(), [0]);
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut octet).unwrap_or(0) == 1 {
                request.push(octet[0]);
            }
            let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let length = head.split("content-length:").nth(1).and_then(|rest| rest.lines().next()?.trim().parse().ok());
            let mut sent = vec![0; length.unwrap_or(0)];
            stream.read_exact(&mut sent).unwrap();
            let sent = String::from_utf8_lossy(&sent);
            let line = String::from_utf8_lossy(&request).lines().next().unwrap_or_default().to_string();
            let body = match line.split(' ').collect::<Vec<_>>()[..] {
                ["GET", "/", _] => "<html><body><h2>Suche</h2><form method=\"get\" action=\"find\"><label for=\"q\">Begriff:</label><br/>\
                                    <input type=\"text\" id=\"q\" name=\"q\" size=\"20\" maxlength=\"100\"/><br/><input type=\"submit\" value=\"Suchen\"/></form>\
                                    <form method=\"post\" action=\"note\"><input name=\"note\"/><input type=\"submit\" value=\"Merken\"/></form></body></html>"
                    .to_string(),
                ["GET", path, _] if path.starts_with("/find?") => format!("<html><body><p>Gefunden: {}</p></body></html>", &path[6..]),
                ["POST", "/note", _] => format!("<html><body><p>Gemerkt: {sent}</p></body></html>"),
                _ => "<html><body>?</body></html>".to_string(),
            };
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    address
}

/// The page has an input field and a button. What the user types goes through the station to the web
/// site, with GET in the address and with POST behind it.
#[test]
fn radio_fills_in_the_forms_of_a_web_page() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        cell.test.config.state_write().wap_page_override = Some(CfgWapPage {
            brew: false,
            custom: true,
            url: web_site_with_forms(),
            open: false,
        });
        cell.radios[0].browser.path = "/".to_string();
        cell.run_until(10, Cell::all_pages_arrived);
        let page = String::from_utf8(cell.radios[0].browser.pages[0].clone()).unwrap();
        let field = "<input type=\"text\" name=\"q\" value=\"\" maxlength=\"100\"/><br/><input type=\"submit\" value=\"Suchen\"/></form>";
        assert!(page.starts_with("<html><body>Suche<br/>Begriff:<br/><form action=\"/u/") && page.contains(field), "{page}");
        let action = |method: &str| {
            let end = page.find(&format!("\" method=\"{method}\">")).unwrap();
            page[..end].rsplit('"').next().unwrap().to_string()
        };

        // The browser puts what was typed behind the address of the form
        cell.radios[0].browser.path = format!("http://10.0.0.1{}?q=tetra+funk", action("get"));
        cell.radios[0].browser.open(1);
        cell.run_until(10, Cell::all_pages_arrived);
        assert_eq!(String::from_utf8_lossy(&cell.radios[0].browser.pages[1]), "<html><body>Gefunden: q=tetra+funk<br/><a href=\"/\">Home</a></body></html>");

        // With POST it sends it behind its request
        cell.radios[0].browser.path = action("post");
        cell.radios[0].browser.sent = Some(b"note=Sked+um+8".to_vec());
        cell.radios[0].browser.open(1);
        cell.run_until(10, Cell::all_pages_arrived);
        assert_eq!(String::from_utf8_lossy(&cell.radios[0].browser.pages[2]), "<html><body>Gemerkt: note=Sked+um+8<br/><a href=\"/\">Home</a></body></html>");
        // The browser is told to keep none of them: the same search asks again
        assert_eq!((cell.radios[0].browser.kept.clone(), cell.radios[0].browser.failures), (vec![false, false, false], 0));
    });
}

/// A radio opens the page of the operator's choice and follows a link in it
fn open_web_page(delay: Duration, seconds: u32) -> Cell {
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
    cell.test.config.state_write().wap_page_override = Some(CfgWapPage {
        brew: false,
        custom: true,
        url: web_site(delay),
        open: false,
    });
    cell.radios[0].browser.path = "/".to_string();
    cell.run_until(seconds, Cell::all_pages_arrived);
    let page = String::from_utf8(cell.radios[0].browser.pages[0].clone()).unwrap();
    assert!(page.starts_with("<html><body>Verein<br/><a href=\"/u/") && page.ends_with("</body></html>"), "{page}");
    // The page fills one answer of the browser, which takes 1 400 octets, and so comes in one part
    assert!(page.contains(&"Funk ".repeat(199)) && !page.contains("1/") && page.len() <= 1400 - 4, "{page}");
    assert_eq!(cell.radios[0].browser.assembled, 0, "one packet");

    let link = page.split('"').nth(1).unwrap().to_string();
    cell.radios[0].browser.path = link;
    cell.radios[0].browser.open(1);
    cell.run_until(seconds, Cell::all_pages_arrived);
    assert_eq!(
        String::from_utf8_lossy(&cell.radios[0].browser.pages[1]),
        "<html><body>Wetter<br/>Sonnig, 25 Grad<br/><a href=\"/\">Home</a></body></html>"
    );
    assert_eq!(cell.radios[0].browser.failures, 0);
    cell
}

/// A web site whose first page has 7 500 octets of text. Returns its address.
fn long_web_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 1024];
            let _ = stream.read(&mut head).unwrap();
            let body = format!("<html><body><h1>Chronik</h1><p>{}Ende</p></body></html>", "Funk ".repeat(1500));
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    address
}

/// A radio whose browser `prepare` has changed opens [`long_web_site`], then the parts behind the first
fn open_long_page(prepare: impl FnOnce(&mut Browser), seconds: u32) -> Cell {
    open_long_page_on(Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]), prepare, seconds)
}

fn open_long_page_on(mut cell: Cell, prepare: impl FnOnce(&mut Browser), seconds: u32) -> Cell {
    cell.test.config.state_write().wap_page_override = Some(CfgWapPage {
        brew: false,
        custom: true,
        url: long_web_site(),
        open: false,
    });
    cell.radios[0].browser.path = "/".to_string();
    prepare(&mut cell.radios[0].browser);
    cell.run_until(seconds, Cell::all_pages_arrived);
    loop {
        let page = String::from_utf8(cell.radios[0].browser.pages.last().unwrap().clone()).unwrap();
        assert!(page.starts_with("<html><body>") && page.ends_with("</body></html>"), "{page}");
        // The link to the next part
        let Some(next) = page.split("<a href=\"").find(|link| link.split('"').nth(1).is_some_and(|text| text.starts_with(">&gt;&gt;</a>"))) else {
            break;
        };
        cell.radios[0].browser.path = next.split('"').next().unwrap().to_string();
        cell.radios[0].browser.open(1);
        cell.run_until(seconds, Cell::all_pages_arrived);
    }
    cell
}

/// The text of the parts of [`long_web_site`], without what the station puts around them
fn text_of_parts(browser: &Browser) -> String {
    let parts = browser.pages.iter().map(|page| {
        let page = String::from_utf8_lossy(page).into_owned();
        let text = page.strip_prefix("<html><body>").unwrap().to_string();
        text.split("<br/>").filter(|line| !line.contains("<a href=")).collect::<Vec<_>>().join(" ")
    });
    parts.collect::<Vec<_>>().join(" ")
}

fn whole_text() -> String {
    format!("Chronik {}Ende", "Funk ".repeat(1500))
}

/// A browser that takes its answers in segments, as the one of the radio in the field log says with
/// its Invoke and with the 327 680 octets of its Client-SDU: a long page comes in parts of up to
/// 4 000 octets, each in several packets that the browser acknowledges one by one (WAP-224-WTP 7.14).
#[test]
fn long_page_comes_in_answers_of_several_packets() {
    Warnings::none_in(|| {
        let cell = open_long_page(|_| {}, 60);
        let browser = &cell.radios[0].browser;
        assert_eq!(text_of_parts(browser), whole_text());
        let sizes: Vec<usize> = browser.pages.iter().map(Vec::len).collect();
        assert_eq!(sizes.len(), 2, "{sizes:?}");
        assert!(sizes[0] > 3 * 1399 - 500 && sizes[0] <= 4000, "{sizes:?}");
        assert_eq!((browser.assembled, browser.failures, browser.repeated_packets), (2, 0, 0));
        // The browser is told to keep no web page
        assert_eq!(browser.kept, [false, false]);
    });
}

/// The Ack of a packet gets lost: the station sends the packet again, with the re-transmission
/// indicator, and the answer arrives all the same (WAP-224-WTP 7.14.3).
#[test]
fn packet_without_an_acknowledgement_is_sent_again() {
    // The first and the second packet of the first part, and the last packet of the last part: the
    // browser has the whole answer then, and acknowledges the packet when it comes again
    for lost in [(0, 0), (0, 1), (1, 2)] {
        let mut cell = open_long_page(|browser| browser.loses_ack_of = Some(lost), 90);
        cell.run_until(30, |cell| cell.radios[0].browser.repeated_packets > 0 && cell.all_pages_arrived());
        let browser = &cell.radios[0].browser;
        assert_eq!(text_of_parts(browser), whole_text(), "{lost:?}");
        assert_eq!((browser.assembled, browser.failures, browser.repeated_packets), (2, 0, 1), "{lost:?}");
        // The station has the acknowledgement and sends nothing more
        cell.run_for(30 * SECOND);
        assert_eq!(cell.radios[0].browser.repeated_packets, 1, "{lost:?}");
    }
}

/// A packet arrives damaged, and the browser asks for it again with a Negative Ack (WAP-224-WTP
/// 7.14.4): the station sends it again at once.
#[test]
fn packet_that_the_browser_asks_for_is_sent_again() {
    Warnings::none_in(|| {
        let cell = open_long_page(|browser| browser.nacks_once = Some(1), 60);
        let browser = &cell.radios[0].browser;
        assert_eq!(text_of_parts(browser), whole_text());
        assert_eq!((browser.assembled, browser.failures, browser.repeated_packets), (2, 0, 1));
    });
}

/// The same browser, but one that is slow to ask again: the station sends the first packet three
/// times, gives the answer up, and has the part of one packet ready when the browser asks.
#[test]
fn browser_that_stays_silent_gets_its_pages_in_one_packet() {
    let cell = open_long_page(
        |browser| {
            browser.segments = Segments::Ignores;
            browser.retry_interval = 60 * SECOND as i32;
        },
        200,
    );
    let browser = &cell.radios[0].browser;
    assert_eq!(text_of_parts(browser), whole_text());
    assert_eq!((browser.assembled, browser.failures, browser.dropped_packets), (0, 0, 3));
    assert!(browser.pages.iter().all(|page| page.len() <= 1400 - 4));
}

/// A browser whose Invoke says that it takes segments, but that drops an answer in several packets
/// and asks again: the station sends the first packet again, then takes the browser at what it does
/// and answers the repeated request with a part that fills one packet. From then on the pages of
/// this radio come that way.
#[test]
fn browser_that_drops_segments_gets_its_pages_in_one_packet() {
    let cell = open_long_page(|browser| browser.segments = Segments::Ignores, 120);
    let browser = &cell.radios[0].browser;
    assert_eq!(text_of_parts(browser), whole_text());
    assert_eq!((browser.assembled, browser.failures, browser.dropped_packets), (0, 0, 2));
    assert!(browser.pages.len() >= 6 && browser.pages.iter().all(|page| page.len() <= 1400 - 4), "{} parts", browser.pages.len());
}

/// A browser that aborts an answer in several packets, because its WTP has no segmentation
/// (WAP-224-WTP table 19): the user tries again and gets the page in parts of one packet.
#[test]
fn browser_that_aborts_segments_gets_its_pages_in_one_packet() {
    let cell = open_long_page(|browser| browser.segments = Segments::Aborts, 120);
    let browser = &cell.radios[0].browser;
    assert_eq!(text_of_parts(browser), whole_text());
    assert_eq!((browser.assembled, browser.aborts, browser.failures), (0, 1, 0));
    assert!(browser.pages.iter().all(|page| page.len() <= 1400 - 4));
}

/// A browser whose Invoke has both trailer flags takes no segments (WAP-224-WTP table 12): the station
/// names the 1 400 octets of one packet at the Connect, and its pages come in parts of that size.
#[test]
fn browser_without_segmentation_gets_its_pages_in_one_packet() {
    Warnings::none_in(|| {
        let cell = open_long_page(|browser| browser.segments = Segments::Refuses, 120);
        let browser = &cell.radios[0].browser;
        assert_eq!(text_of_parts(browser), whole_text());
        assert_eq!((browser.client_sdu, browser.assembled, browser.failures), (1400, 0, 0));
        assert!(browser.pages.len() >= 6 && browser.pages.iter().all(|page| page.len() <= 1400 - 4), "{} parts", browser.pages.len());
    });
}

/// The browser of a radio sends the whole address of what it asks for. One that is not the gateway
/// was typed in on the radio.
#[test]
fn address_typed_on_the_radio_needs_the_switch_and_stays_out_of_the_network() {
    Warnings::none_in(|| {
        let mut cell = open_web_page(Duration::ZERO, 10);
        let ask = |cell: &mut Cell, address: &str| {
            cell.radios[0].browser.path = address.to_string();
            cell.radios[0].browser.open(1);
            cell.run_until(10, Cell::all_pages_arrived);
            String::from_utf8_lossy(cell.radios[0].browser.pages.last().unwrap()).to_string()
        };
        // Switched off, only the path counts, as before
        assert!(ask(&mut cell, "http://192.168.1.1/").contains("Verein"));
        assert!(ask(&mut cell, "http://192.168.1.1/status.xhtml").contains("Welcome to FlowStation"));
        let mut page = cell.test.config.effective_wap_page();
        page.open = true;
        cell.test.config.state_write().wap_page_override = Some(page);
        // Switched on, the station asks for the page, but not in its own network
        for address in ["http://192.168.1.1/", "http://192.168.1.1/status.xhtml", "http://127.0.0.1/u/1"] {
            let answer = ask(&mut cell, address);
            assert!(answer.contains("Address not allowed") && answer.contains("<a href=\"/\">Home</a>"), "{address}: {answer}");
        }
        // The pages of the station are where they were
        assert!(ask(&mut cell, "http://10.0.0.1:9200/").contains("Verein"));
        assert!(ask(&mut cell, "/").contains("Verein"));
        assert!(ask(&mut cell, "status.xhtml").contains("Verein"));
        assert!(ask(&mut cell, "http://10.0.0.1:9200/status.xhtml").contains("Welcome to FlowStation"));
        assert_eq!(cell.radios[0].browser.failures, 0);
    });
}

/// A web site whose page links to another web site, as the results of a search do. Returns its address.
fn web_site_with_results() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 1024];
            let _ = stream.read(&mut head).unwrap();
            let body = "<html><body><p>Treffer</p><a href=\"http://192.0.2.7/seite\">Funkseite</a> <a href=\"mehr\">Mehr</a></body></html>";
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    address
}

/// A search site for old phones. Its results are a deck of WML in which a hit sets a variable and
/// leads to a card of the same deck, whose timer leads on to what the variable holds. Returns its address.
fn search_site() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut request, mut octet) = (Vec::new(), [0]);
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut octet).unwrap_or(0) == 1 {
                request.push(octet[0]);
            }
            let line = String::from_utf8_lossy(&request).lines().next().unwrap_or_default().to_string();
            let body = match line.split(' ').nth(1).and_then(|path| path.strip_prefix("/read?")) {
                Some(query) => format!("<wml><card id=\"read\" title=\"Read\"><p>Gelesen: {}</p></card></wml>", query.replace('&', "&amp;")),
                None => "<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC \"-//WAPFORUM//DTD WML 1.1//EN\" \"http://www.wapforum.org/DTD/wml_1.1.xml\">\
                         <wml><card id=\"results\" title=\"Search\"><p align=\"center\">Results for <b>funk</b></p>\
                         <p><b>1) <anchor>Erster Treffer<go href=\"#load\"><setvar name=\"to\" value=\"/read?a=https%3A%2F%2Fone.example%2F&amp;k=abc\"/></go>\
                         </anchor></b><br/><small>one.example</small></p>\
                         <p><b>2) <anchor>Zweiter Treffer<go href=\"#load\"><setvar name=\"to\" value=\"/read?a=https%3A%2F%2Ftwo.example%2Fx&amp;k=abc\"/></go>\
                         </anchor></b><br/><small>two.example</small></p></card>\
                         <card id=\"load\" title=\"Search\"><onevent type=\"onenterbackward\"><prev/></onevent>\
                         <onevent type=\"ontimer\"><go href=\"$(to:noesc)\"/></onevent><timer value=\"1\"/><p align=\"center\">Loading...</p>\
                         <p align=\"center\"><small><anchor>Still waiting?<go href=\"$(to:noesc)\"/></anchor></small></p></card></wml>"
                    .to_string(),
            };
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/vnd.wap.wml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    address
}

/// The hits of such a search are links on the radio, and each leads to the address its variable holds
#[test]
fn hits_that_lead_through_a_card_of_their_deck_open_on_the_radio() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        cell.test.config.state_write().wap_page_override = Some(CfgWapPage {
            brew: false,
            custom: true,
            url: search_site(),
            open: false,
        });
        cell.radios[0].browser.path = "/".to_string();
        cell.run_until(10, Cell::all_pages_arrived);
        let page = String::from_utf8_lossy(&cell.radios[0].browser.pages[0]).to_string();
        assert!(page.contains("Results for funk") && !page.contains("Loading") && !page.contains("Still waiting"), "{page}");
        for (hit, read) in [("Erster Treffer", "a=https%3A%2F%2Fone.example%2F&amp;k=abc"), ("Zweiter Treffer", "a=https%3A%2F%2Ftwo.example%2Fx&amp;k=abc")] {
            let end = page.find(&format!("\">{hit}</a>")).unwrap_or_else(|| panic!("no link for {hit}: {page}"));
            cell.radios[0].browser.path = format!("http://10.0.0.1:9200{}", page[..end].rsplit('"').next().unwrap());
            cell.radios[0].browser.open(1);
            cell.run_until(10, Cell::all_pages_arrived);
            let answer = String::from_utf8_lossy(cell.radios[0].browser.pages.last().unwrap()).to_string();
            assert!(answer.contains(&format!("Gelesen: {read}")), "{answer}");
        }
        assert_eq!(cell.radios[0].browser.failures, 0);
    });
}

/// The results of a search lead to other web sites. A radio follows them only while it may open web
/// addresses, and never into the network of the station.
#[test]
fn link_to_another_web_site_needs_the_switch_and_stays_out_of_the_network() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        cell.test.config.state_write().wap_page_override = Some(CfgWapPage {
            brew: false,
            custom: true,
            url: web_site_with_results(),
            open: false,
        });
        cell.radios[0].browser.path = "/".to_string();
        cell.run_until(10, Cell::all_pages_arrived);
        let ask = |cell: &mut Cell, address: &str| {
            cell.radios[0].browser.path = address.to_string();
            cell.radios[0].browser.open(1);
            cell.run_until(10, Cell::all_pages_arrived);
            String::from_utf8_lossy(cell.radios[0].browser.pages.last().unwrap()).to_string()
        };
        let switch = |cell: &mut Cell, is_open: bool| {
            let mut page = cell.test.config.effective_wap_page();
            page.open = is_open;
            cell.test.config.state_write().wap_page_override = Some(page);
        };
        // Switched off, the link to the other web site is text
        let page = String::from_utf8_lossy(&cell.radios[0].browser.pages[0]).to_string();
        assert!(page.contains("Treffer") && page.contains("Funkseite <a href=\"/u/") && page.contains(">Mehr</a>"), "{page}");
        // Switched on, it is a link. 192.0.2.7 is no address of the internet (RFC 5737), so the station
        // does not ask there.
        switch(&mut cell, true);
        let page = ask(&mut cell, "http://10.0.0.1:9200/");
        let end = page.find("\">Funkseite</a>").unwrap_or_else(|| panic!("no link: {page}"));
        let link = format!("http://10.0.0.1:9200{}", page[..end].rsplit('"').next().unwrap());
        let answer = ask(&mut cell, &link);
        assert!(answer.contains("Address not allowed") && answer.contains("<a href=\"/\">Home</a>"), "{answer}");
        // Switched off again, the path of the link leads to the start page
        switch(&mut cell, false);
        let page = ask(&mut cell, &link);
        assert!(page.contains("Treffer") && !page.contains(">Funkseite</a>"), "{page}");
        assert_eq!(cell.radios[0].browser.failures, 0);
    });
}

#[test]
fn radio_opens_a_web_page_of_the_operator() {
    Warnings::none_in(|| {
        let mut cell = open_web_page(Duration::ZERO, 10);
        assert_eq!(cell.radios[0].times_on_channel, 1);
        // The status page is still there
        cell.radios[0].browser.path = "/status.xhtml".to_string();
        cell.radios[0].browser.open(1);
        cell.run_until(10, Cell::all_pages_arrived);
        assert!(String::from_utf8_lossy(&cell.radios[0].browser.pages[2]).contains("Welcome to FlowStation"));
        // The web pages are marked as not to be kept
        assert_eq!(cell.radios[0].browser.kept, [false, false, true]);
    });
}

/// The answer comes after the station has sent the radio back to common control. The radio gets it when
/// it repeats its request.
#[test]
fn slow_web_page_arrives_with_the_repeated_request() {
    Warnings::none_in(|| {
        let cell = open_web_page(Duration::from_millis(1000), 60);
        assert!(cell.radios[0].times_on_channel > 1);
    });
}

/// A Brew server whose start page names the radio that asks and shows a picture. Returns its port.
fn brew_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 2048];
            let length = stream.read(&mut head).unwrap();
            let head = String::from_utf8_lossy(&head[..length]).to_ascii_lowercase();
            let path = head.split(' ').nth(1).unwrap();
            assert!(path.starts_with("/brew/wap"), "{head}");
            let issi = head.lines().find_map(|line| line.strip_prefix("x-brew-issi: "));
            let (status, body) = match issi {
                Some(_) if path == "/brew/wap/map.png" => ("200 OK", picture()),
                Some(issi) if head.contains("authorization: digest username=\"100001\"") => ("200 OK", format!("<p>Radio {issi}</p><img src=/brew/wap/map.png alt=Map>").into_bytes()),
                _ => ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n\", qop=\"auth\"", Vec::new()),
            };
            let kind = if path.ends_with(".png") { "image/png" } else { "text/html" };
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&[head.into_bytes(), body].concat());
        }
    });
    port
}

/// A Brew server that cuts its map to what the station names for a picture of this radio: one picture
/// of 5 000 octets where that fits, three strips of one small packet otherwise. Its page says what
/// was named.
fn sized_brew_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 2048];
            let length = stream.read(&mut head).unwrap();
            let head = String::from_utf8_lossy(&head[..length]).to_ascii_lowercase();
            let path = head.split(' ').nth(1).unwrap();
            let value = |name: &str| head.lines().find_map(|line| line.strip_prefix(name));
            let named: usize = value("x-brew-wap-picture: ").map_or(0, |octets| octets.trim().parse().unwrap());
            let (status, body) = match value("x-brew-issi: ") {
                Some(_) if path == "/brew/wap/whole.png" => ("200 OK", sized_picture(5000)),
                Some(_) if path.starts_with("/brew/wap/strip-") => ("200 OK", sized_picture(541)),
                Some(issi) if head.contains("authorization: digest username=\"100001\"") => {
                    let pictures = match named {
                        5000.. => "<img src=/brew/wap/whole.png alt=Map>".to_string(),
                        _ => (0..3).map(|strip| format!("<img src=/brew/wap/strip-{strip}.png alt=Map>")).collect(),
                    };
                    ("200 OK", format!("<p>Radio {issi} picture {named}</p>{pictures}").into_bytes())
                }
                _ => ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n\", qop=\"auth\"", Vec::new()),
            };
            let kind = if path.ends_with(".png") { "image/png" } else { "text/html" };
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&[head.into_bytes(), body].concat());
        }
    });
    port
}

fn sized_picture(octets: u32) -> Vec<u8> {
    (0..octets).map(|i| (i * 7) as u8).collect()
}

/// The page of [`sized_brew_server`] on a radio, and then each of its pictures. Returns what the
/// station has named for a picture and the paths of the pictures.
fn open_map_of_sized_server(cell: &mut Cell, seconds: u32) -> (String, Vec<String>) {
    cell.radios[0].browser.path = "/".to_string();
    if cell.radios[0].browser.pages.is_empty() {
        cell.run_until(seconds, Cell::all_pages_arrived);
    } else {
        cell.radios[0].browser.open(1);
        cell.run_until(seconds, Cell::all_pages_arrived);
    }
    let page = String::from_utf8_lossy(cell.radios[0].browser.pages.last().unwrap()).to_string();
    let named = page.split("picture ").nth(1).unwrap_or_else(|| panic!("{page}")).split('<').next().unwrap().to_string();
    let paths: Vec<String> = page.split("<img src=\"").skip(1).map(|rest| rest.split('"').next().unwrap().to_string()).collect();
    for path in &paths {
        cell.radios[0].browser.path = path.clone();
        cell.radios[0].browser.open(1);
        cell.run_until(seconds, Cell::all_pages_arrived);
    }
    (named, paths)
}

/// The station tells the Brew server how large a picture may be for the radio that asks. A browser
/// that takes answers of several packets gets the map as one picture, one that takes a packet of
/// 1 400 octets gets it in strips, as before.
#[test]
fn brew_server_cuts_its_map_for_what_the_browser_takes() {
    Warnings::none_in(|| {
        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        show_brew_server(&mut cell, sized_brew_server(), 100001, "secret");
        let (named, paths) = open_map_of_sized_server(&mut cell, 60);
        let browser = &cell.radios[0].browser;
        assert_eq!((named.as_str(), paths.len()), ("8188", 1), "the Client-SDU of 8 192 without the Reply header");
        assert_eq!((browser.content_types[1], &browser.pages[1]), (0xA0, &sized_picture(5000)));
        assert_eq!((browser.assembled, browser.failures), (1, 0), "the picture came in several packets");

        let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
        show_brew_server(&mut cell, sized_brew_server(), 100001, "secret");
        cell.radios[0].browser.segments = Segments::Refuses;
        let (named, paths) = open_map_of_sized_server(&mut cell, 60);
        let browser = &cell.radios[0].browser;
        assert_eq!((named.as_str(), paths.len()), ("1396", 3), "one packet of 1 400 octets without the Reply header");
        assert!(browser.pages[1..].iter().all(|strip| *strip == sized_picture(541)) && browser.pages.len() == 4);
        assert_eq!((browser.assembled, browser.failures), (0, 0));
    });
}

/// A browser that says it takes answers of several packets and then aborts them: the one picture
/// fails once. The station then names the room of one packet, and the map comes in strips.
#[test]
fn browser_that_aborts_segments_gets_the_map_in_strips_the_next_time() {
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
    show_brew_server(&mut cell, sized_brew_server(), 100001, "secret");
    cell.radios[0].browser.segments = Segments::Aborts;
    let (named, paths) = open_map_of_sized_server(&mut cell, 120);
    assert_eq!((named.as_str(), paths.len()), ("8188", 1));
    let browser = &cell.radios[0].browser;
    assert_eq!((browser.aborts, browser.assembled), (1, 0));
    assert_ne!(browser.pages[1], sized_picture(5000), "the picture did not arrive");
    // The user opens the map again
    let (named, paths) = open_map_of_sized_server(&mut cell, 120);
    let browser = &cell.radios[0].browser;
    assert_eq!((named.as_str(), paths.len()), ("1396", 3));
    let strips = &browser.pages[browser.pages.len() - 3..];
    assert!(strips.iter().all(|strip| *strip == sized_picture(541)), "{:?}", strips.iter().map(Vec::len).collect::<Vec<_>>());
    assert_eq!((browser.aborts, browser.assembled), (1, 0));
}

/// A Brew server whose menu is built for the browser of the radio. It fills the room that the station
/// has named for it to the last octet.
fn styled_brew_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 2048];
            let length = stream.read(&mut head).unwrap();
            let head = String::from_utf8_lossy(&head[..length]).to_ascii_lowercase();
            let value = |name: &str| head.lines().find_map(|line| line.strip_prefix(name)).map(str::to_string);
            let (status, body) = match (value("x-brew-issi: "), value("x-brew-wap-room: ")) {
                (Some(issi), Some(room)) => {
                    let style = ".t{color:#fff}";
                    let content = format!("<div class=\"t\">Radio {issi} room {room}</div>");
                    let rest = room.parse::<usize>().unwrap().saturating_sub(style.len() + content.len());
                    let page = format!("<html><head><style>{style}</style></head><body>{content}{}</body></html>", "x".repeat(rest));
                    ("200 OK\r\nX-Brew-Wap-Page: ready", page)
                }
                _ => ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n\", qop=\"auth\"", String::new()),
            };
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&[head.into_bytes(), body.into_bytes()].concat());
        }
    });
    port
}

/// The menu of [`styled_brew_server`] on a radio whose link takes TL-SDUs of N.271 `max_tl_sdu_len`
fn open_styled_page(max_tl_sdu_len: u8) -> Browser {
    open_styled_page_as(max_tl_sdu_len, |_| {})
}

/// The same with a browser that `prepare` has changed before
fn open_styled_page_as(max_tl_sdu_len: u8, prepare: impl FnOnce(&mut Browser)) -> Browser {
    let habits = Habits { max_tl_sdu_len, ..Habits::field() };
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, habits, 1, 1)]);
    show_brew_server(&mut cell, styled_brew_server(), 100001, "secret");
    cell.radios[0].browser.path = "/".to_string();
    prepare(&mut cell.radios[0].browser);
    cell.run_until(40, Cell::all_pages_arrived);
    assert_eq!(cell.radios[0].browser.failures, 0);
    cell.radios.remove(0).browser
}

#[test]
fn radio_opens_a_page_that_the_brew_server_has_built_for_it() {
    // The browser says that it takes its answers in segments: the station has named the room of two
    // packets of 1 400 octets, and the page fills them
    let browser = open_styled_page(6);
    let page = String::from_utf8_lossy(&browser.pages[0]);
    assert_eq!((browser.client_sdu, page.len()), (8192, 2 * (1400 - 4) - 2), "Reply header and Cache-Control come off");
    assert_eq!((browser.assembled, browser.repeated_packets), (1, 0));
    let start = "<html><head><style type=\"text/css\">.t{color:#fff}</style></head><body><div class=\"t\">Radio 2320972 room ";
    assert!(page.starts_with(start) && page.ends_with("x</body></html>"), "{page}");
    assert_eq!((browser.content_types[0], browser.kept[0]), (0xC5, false));
    assert_eq!(browser.reconnects, 0);
}

/// A browser that takes one packet only gets the page that the Brew server has built for it in one.
#[test]
fn page_built_for_a_browser_without_segmentation_fits_one_packet() {
    let browser = open_styled_page_as(6, |browser| browser.segments = Segments::Refuses);
    let page = String::from_utf8_lossy(&browser.pages[0]);
    assert_eq!((browser.client_sdu, page.len(), browser.assembled), (1400, 1400 - 4 - 2, 0));
    assert!(page.contains("<div class=\"t\">Radio 2320972 room ") && page.ends_with("x</body></html>"), "{page}");
}

/// A browser that says it takes several packets and then aborts them: the page fails once, and the next
/// one is built for one packet.
#[test]
fn page_built_for_a_browser_that_aborts_segments_fits_one_packet_the_next_time() {
    let habits = Habits { max_tl_sdu_len: 6, ..Habits::field() };
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, habits, 1, 1)]);
    show_brew_server(&mut cell, styled_brew_server(), 100001, "secret");
    cell.radios[0].browser.path = "/".to_string();
    cell.radios[0].browser.segments = Segments::Aborts;
    cell.run_until(40, Cell::all_pages_arrived);
    cell.radios[0].browser.open(1);
    cell.run_until(40, Cell::all_pages_arrived);
    let browser = &cell.radios[0].browser;
    let page = String::from_utf8_lossy(browser.pages.last().unwrap());
    assert_eq!((browser.aborts, browser.assembled, page.len()), (1, 0, 1400 - 4 - 2));
    assert!(page.contains("<div class=\"t\">Radio 2320972 room "), "{page}");
}

/// A radio keeps the session of its browser when the station restarts. The station has no such
/// session and says so (WAP-230-WSP clause 7.1.5): the browser connects again and gets the page that
/// is made for it, not the text of a browser the station knows nothing about.
#[test]
fn radio_with_a_session_from_before_a_restart_connects_again() {
    for resumes in [false, true] {
        let browser = open_styled_page_as(6, |browser| if resumes { browser.resume_session() } else { browser.keep_session() });
        assert_eq!(browser.reconnects, 1, "resumes: {resumes}");
        let page = String::from_utf8_lossy(&browser.pages[0]);
        assert_eq!((browser.client_sdu, page.len()), (8192, 2 * (1400 - 4) - 2), "resumes: {resumes}");
        assert!(page.contains("<div class=\"t\">Radio 2320972 room ") && page.ends_with("x</body></html>"), "{page}");
    }
}

#[test]
fn radio_with_a_shorter_link_gets_a_page_that_fits_it() {
    // TL-SDUs of 1 024 octets: FCS, SN-DATA header, IP, UDP and WTP headers come off (4 + 3 + 31)
    let browser = open_styled_page(5);
    let page = String::from_utf8_lossy(&browser.pages[0]);
    assert_eq!((browser.client_sdu, page.len()), (8192, 2 * (1024 - 38 - 4) - 2));
    assert!(page.contains("<div class=\"t\">Radio 2320972 room ") && page.ends_with("x</body></html>"), "{page}");
}

/// A radio with a browser of WAP 1 beside one with a browser of WAP 2, at a Brew server that builds
/// its menu for the radio: the first gets the text of the menu as a deck of WML in its binary form, the
/// other the page that is built for it, as before.
#[test]
fn radio_with_a_browser_of_wap_1_gets_its_pages_as_wml() {
    let habits = Habits { max_tl_sdu_len: 6, ..Habits::field() };
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, habits.clone(), 1, 1), Radio::new(2320973, habits, 1, 2)]);
    show_brew_server(&mut cell, styled_brew_server(), 100001, "secret");
    cell.radios[0].browser.of_wap_1();
    for radio in &mut cell.radios {
        radio.browser.path = "/".to_string();
    }
    cell.run_until(40, Cell::all_pages_arrived);
    let (old, new) = (&cell.radios[0].browser, &cell.radios[1].browser);
    assert_eq!((old.failures, new.failures), (0, 0));
    // The Brew server was told that there is no room for a page built for this radio
    assert_eq!((old.content_types[0], old.kept[0]), (0x94, false));
    assert_eq!(packet_radio::read_deck(&old.pages[0]), ("Radio 2320972 room 0".to_string(), Vec::new()));
    let page = String::from_utf8_lossy(&new.pages[0]);
    assert_eq!((new.content_types[0], page.len()), (0xC5, 2 * (1400 - 4) - 2));
    assert!(page.contains("<div class=\"t\">Radio 2320973 room "), "{page}");

    // The status page of the station comes as WML too
    cell.radios[0].browser.path = "/status.wml?s=1".to_string();
    cell.radios[0].browser.open(1);
    cell.run_until(30, Cell::all_pages_arrived);
    let old = &cell.radios[0].browser;
    let (text, links) = packet_radio::read_deck(&old.pages[1]);
    assert_eq!(old.content_types[1], 0x94);
    assert!(text.starts_with("Health 2/") && text.contains("\nHealth "), "{text}");
    assert_eq!(links, ["/status.wml?s=0", "/status.wml?s=2", "/"]);
}

/// A Brew server whose operator has chosen WML for all radios. Its pages are plain ones.
fn wml_brew_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = [0; 2048];
            let length = stream.read(&mut head).unwrap();
            let head = String::from_utf8_lossy(&head[..length]).to_ascii_lowercase();
            let path = head.split(' ').nth(1).unwrap();
            let issi = head.lines().find_map(|line| line.strip_prefix("x-brew-issi: "));
            let (status, body) = match issi {
                Some(issi) if path == "/brew/wap" => ("200 OK\r\nX-Brew-Wap-Markup: wml", format!("Radio {issi}<br><a href=/brew/wap/two>Two</a>")),
                Some(_) => ("200 OK\r\nX-Brew-Wap-Markup: wml", "Gr&uuml;&szlig;e<br><a href=/brew/wap>Menu</a>".to_string()),
                None => ("401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"brew\", nonce=\"n\", qop=\"auth\"", String::new()),
            };
            let head = format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(&[head.into_bytes(), body.into_bytes()].concat());
        }
    });
    port
}

/// The operator of the Brew server has chosen WML: a browser that names no markup, which would get
/// XHTML, gets decks of WML, and its links lead on through the station.
#[test]
fn brew_server_has_the_station_send_wml() {
    let mut cell = Cell::new(1, 0, vec![Radio::new(2320972, Habits::field(), 1, 1)]);
    show_brew_server(&mut cell, wml_brew_server(), 100001, "secret");
    cell.radios[0].browser.path = "/".to_string();
    cell.run_until(30, Cell::all_pages_arrived);
    let browser = &cell.radios[0].browser;
    let (text, links) = packet_radio::read_deck(&browser.pages[0]);
    assert_eq!((browser.content_types[0], text.as_str(), links.len()), (0x94, "Radio 2320972\nTwo", 1), "{links:?}");
    assert!(links[0].starts_with("/u/"), "{links:?}");

    cell.radios[0].browser.path = links[0].clone();
    cell.radios[0].browser.open(1);
    cell.run_until(30, Cell::all_pages_arrived);
    let browser = &cell.radios[0].browser;
    let (text, links) = packet_radio::read_deck(&browser.pages[1]);
    assert_eq!((browser.content_types[1], text.as_str(), links.len()), (0x94, "Grüße\nMenu", 1), "{links:?}");
    assert_eq!(browser.failures, 0);
}

/// As large as one answer to a radio can be
fn picture() -> Vec<u8> {
    (0..541u32).map(|i| (i * 7) as u8).collect()
}

fn show_brew_server(cell: &mut Cell, port: u16, username: u32, password: &str) {
    let mut config = (*cell.test.config.config()).clone();
    config.brew = Some(apply_brew_patch(CfgBrewDto {
        host: "127.0.0.1".to_string(),
        port,
        username,
        password: password.to_string(),
        ..Default::default()
    }));
    config.cell.wap_page = CfgWapPage {
        brew: true,
        custom: false,
        url: String::new(),
        open: false,
    };
    cell.test.config.replace_config(config).unwrap();
}

#[test]
fn radios_open_the_pages_of_the_brew_server() {
    let issis = [2320972, 2320973, 2320974];
    let mut cell = Cell::new(1, 0, (1..).zip(issis).map(|(seed, issi)| Radio::new(issi, Habits::field(), 1, seed)).collect());
    show_brew_server(&mut cell, brew_server(), 100001, "secret");
    for radio in &mut cell.radios {
        radio.browser.path = "/".to_string();
    }
    cell.run_until(30, Cell::all_pages_arrived);
    for (radio, issi) in cell.radios.iter().zip(issis) {
        let page = String::from_utf8_lossy(&radio.browser.pages[0]);
        assert!(page.starts_with(&format!("<html><body>Radio {issi}<br/><img src=\"/u/")), "{page}");
        assert!(page.ends_with("\" alt=\"Map\"/></body></html>"), "{page}");
        assert!(!radio.browser.kept[0], "the browser asks for the page again the next time");
    }
    for radio in &mut cell.radios {
        let path = String::from_utf8_lossy(&radio.browser.pages[0]).split('"').nth(1).unwrap().to_string();
        radio.browser.path = path;
        radio.browser.open(1);
    }
    cell.run_until(30, Cell::all_pages_arrived);
    for radio in &cell.radios {
        assert_eq!((radio.browser.content_types[1], &radio.browser.pages[1]), (0xA0, &picture()));
        assert!(radio.browser.kept[1], "a picture does not change");
    }
}
