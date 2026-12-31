mod common;

use common::ComponentTest;
use tetra_config::bluestation::{CfgWapIp, StackMode};
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, Sap, SsiType, TdmaTime, TetraAddress, TimeslotOwner, debug};
use tetra_entities::sndcp::ip;
use tetra_pdus::umac::enums::access_assign_dl_usage::AccessAssignDlUsage;
use tetra_pdus::umac::enums::access_assign_ul_usage::AccessAssignUlUsage;
use tetra_pdus::umac::pdus::access_assign::AccessAssign;
use tetra_pdus::llc::pdus::bl_ack::BlAck;
use tetra_pdus::umac::pdus::mac_resource::MacResource;
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::ltpd::LtpdMleUnitdataInd;
use tetra_saps::sapmsg::{SapMsg, SapMsgInner};
use tetra_saps::tma::TmaUnitdataInd;
use tetra_saps::tmv::{TmvUnitdataReq, TmvUnitdataReqSlot};

const MAIN_CARRIER: u16 = 1521;
/// The timeslot SNDCP assigns as the packet data channel.
const PDCH_TS: u8 = 4;
/// MLE protocol discriminator for SNDCP.
const MLE_PD_SNDCP: u64 = 0b100;
const SN_ACTIVATE_PDP_CONTEXT_DEMAND: u64 = 0;
const SN_UNITDATA: u64 = 4;
const SN_DATA_TRANSMIT_REQUEST: u64 = 6;
const SN_RECONNECT: u64 = 9;

fn ms_address() -> TetraAddress {
    TetraAddress {
        ssi: 2065022,
        ssi_type: SsiType::Issi,
    }
}

/// Another MS on the cell
fn other_ms() -> TetraAddress {
    TetraAddress {
        ssi: 2065023,
        ssi_type: SsiType::Issi,
    }
}

/// A BS stack with the WAP gateway enabled and the given entities live.
fn wap_stack(components: Vec<TetraEntity>, sinks: Vec<TetraEntity>) -> ComponentTest {
    let mut config = ComponentTest::get_default_test_config(StackMode::Bs);
    config.cell.wap_ip = Some(CfgWapIp {
        enabled: true,
        address: [10, 0, 0, 1],
        port: 9200,
        response_ttl: 32,
        max_request_payload_bytes: 1024,
        timeslots: 1,
    });
    let mut test = ComponentTest::from_config(config, Some(TdmaTime { h: 0, m: 1, f: 1, t: 1 }));
    test.populate_entities(components, sinks);
    test
}

/// An uplink SN-PDU as MLE delivers it to SNDCP: the 3-bit MLE discriminator, then the PDU.
fn uplink(link_id: u32, write_pdu: impl FnOnce(&mut BitBuffer)) -> SapMsg {
    uplink_from(ms_address(), link_id, write_pdu)
}

fn uplink_from(address: TetraAddress, link_id: u32, write_pdu: impl FnOnce(&mut BitBuffer)) -> SapMsg {
    let mut sdu = BitBuffer::new_autoexpand(32);
    sdu.write_bits(MLE_PD_SNDCP, 3);
    write_pdu(&mut sdu);
    sdu.seek(0);
    SapMsg {
        sap: Sap::TlpdSap,
        src: TetraEntity::Mle,
        dest: TetraEntity::Sndcp,
        msg: SapMsgInner::LtpdMleUnitdataInd(LtpdMleUnitdataInd {
            sdu,
            endpoint_id: 0,
            link_id,
            advanced_link: false,
            max_tl_sdu_octets: None,
            received_tetra_address: address,
            chan_change_resp_req: false,
            chan_change_handle: None,
        }),
    }
}

/// SN-ACTIVATE PDP CONTEXT DEMAND (table 28.24) without optional elements: the MS asks for the
/// given IPv4 address (static), or leaves the address to the station (dynamic).
fn uplink_activate(address: TetraAddress, nsapi: u64, static_ipv4: Option<[u8; 4]>) -> SapMsg {
    uplink_from(address, 1, |sdu| {
        sdu.write_bits(SN_ACTIVATE_PDP_CONTEXT_DEMAND, 4);
        sdu.write_bits(1, 4); // SNDCP version
        sdu.write_bits(nsapi, 4);
        match static_ipv4 {
            Some(ipv4) => {
                sdu.write_bits(0, 3); // Address type identifier in demand: IPv4 static address
                sdu.write_bits(u64::from(u32::from_be_bytes(ipv4)), 32);
            }
            None => sdu.write_bits(1, 3), // IPv4 dynamic address negotiation
        }
        sdu.write_bits(0, 4); // Packet data MS type
        sdu.write_bits(0, 8); // PCOMP negotiation
        sdu.write_bits(0, 1); // O-bit
    })
}

/// What the station answers to an SN-ACTIVATE PDP CONTEXT DEMAND
#[derive(Debug, PartialEq)]
enum Activation {
    /// SN-ACTIVATE PDP CONTEXT ACCEPT (table 28.23) with the type identifier in accept and the address
    Accept { tia: u8, ipv4: [u8; 4] },
    /// SN-ACTIVATE PDP CONTEXT REJECT (table 28.25) with the activation reject cause
    Reject { cause: u8 },
}

/// The MS asks for a PDP context; the answer has to be for this MS and this NSAPI.
fn activate(test: &mut ComponentTest, address: TetraAddress, nsapi: u64, static_ipv4: Option<[u8; 4]>) -> Activation {
    test.submit_message(uplink_activate(address, nsapi, static_ipv4));
    test.run_stack(Some(1));
    let reqs: Vec<_> = test
        .dump_sinks()
        .into_iter()
        .filter_map(|m| match m.msg {
            SapMsgInner::TlaTlDataReqBl(req) => Some(req),
            _ => None,
        })
        .collect();
    assert_eq!(reqs.len(), 1, "one answer to the demand");
    assert_eq!(reqs[0].main_address, address);
    let pdu = sn_pdu_bits(&reqs[0]);
    let field = |from: usize, len: usize| u32::from_str_radix(&pdu[from..from + len], 2).unwrap();
    assert_eq!(field(4, 4) as u64, nsapi);
    match field(0, 4) {
        // Type, NSAPI, PDU priority max (3), READY, STANDBY and RESPONSE_WAIT timer (4 each), type
        // identifier in accept (3), IPv4 address (32), PCOMP negotiation (8), MTU (3), O-bit
        0 => {
            assert_eq!(pdu.len(), 70, "{pdu}");
            Activation::Accept {
                tia: field(23, 3) as u8,
                ipv4: field(26, 32).to_be_bytes(),
            }
        }
        // Type, NSAPI, activation reject cause (8), O-bit
        3 => {
            assert_eq!((pdu.len(), &pdu[16..]), (17, "0"), "{pdu}");
            Activation::Reject { cause: field(8, 8) as u8 }
        }
        other => panic!("SN PDU type {other}: {pdu}"),
    }
}

const TIA_STATIC: u8 = 1;
const TIA_DYNAMIC: u8 = 2;
/// Activation reject causes (table 28.46)
const DYNAMIC_ADDRESS_POOL_EMPTY: u8 = 7;
const STATIC_ADDRESS_IN_USE: u8 = 9;
/// The addresses of `ms_address()` and `other_ms()` when they leave the choice to the station
const OWN: [u8; 4] = [10, 31, 130, 126];
const OWN_OF_OTHER: [u8; 4] = [10, 31, 130, 127];

/// Radios that leave the address to the station must not all get the same one.
#[test]
fn every_ms_gets_an_address_of_its_own() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN });
    assert_eq!(activate(&mut test, other_ms(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN_OF_OTHER });
    // An MS that asks again, as after it was switched off and on, keeps its address
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN });
}

/// Clause 28.3.3.0: a request for an address that another PDP context has is not accepted.
#[test]
fn static_address_of_another_pdp_context_is_rejected() {
    let wanted = [192, 168, 1, 50];
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, ms_address(), 1, Some(wanted)), Activation::Accept { tia: TIA_STATIC, ipv4: wanted });
    assert_eq!(activate(&mut test, other_ms(), 1, Some(wanted)), Activation::Reject { cause: STATIC_ADDRESS_IN_USE });
    // Also for a second PDP context of the MS that has it
    assert_eq!(activate(&mut test, ms_address(), 2, Some(wanted)), Activation::Reject { cause: STATIC_ADDRESS_IN_USE });
    // The MS that has it may ask for it again, and the other one gets another address
    assert_eq!(activate(&mut test, ms_address(), 1, Some(wanted)), Activation::Accept { tia: TIA_STATIC, ipv4: wanted });
    let free = [192, 168, 1, 51];
    assert_eq!(activate(&mut test, other_ms(), 1, Some(free)), Activation::Accept { tia: TIA_STATIC, ipv4: free });
    // The address of an MS that the station has turned down is not taken
    assert_eq!(activate(&mut test, other_ms(), 2, Some(OWN)), Activation::Accept { tia: TIA_STATIC, ipv4: OWN });
}

/// An MS that leaves the address to the station is turned down when the station has none for it.
#[test]
fn dynamic_request_is_rejected_when_the_address_of_the_ms_is_taken() {
    // Another MS has asked for just this address
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, other_ms(), 1, Some(OWN)), Activation::Accept { tia: TIA_STATIC, ipv4: OWN });
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Reject { cause: DYNAMIC_ADDRESS_POOL_EMPTY });

    // The MS has it for another PDP context
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN });
    assert_eq!(activate(&mut test, ms_address(), 2, None), Activation::Reject { cause: DYNAMIC_ADDRESS_POOL_EMPTY });

    // It is the address of the WAP gateway
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    let first = TetraAddress { ssi: 1, ssi_type: SsiType::Issi };
    assert_eq!(activate(&mut test, first, 1, None), Activation::Reject { cause: DYNAMIC_ADDRESS_POOL_EMPTY });
    let second = TetraAddress { ssi: 2, ssi_type: SsiType::Issi };
    assert_eq!(activate(&mut test, second, 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: [10, 0, 0, 2] });
}

/// An address is free again when its PDP context is deactivated.
#[test]
fn address_is_free_after_the_deactivation() {
    let wanted = [192, 168, 1, 50];
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, ms_address(), 1, Some(wanted)), Activation::Accept { tia: TIA_STATIC, ipv4: wanted });
    assert_eq!(activate(&mut test, other_ms(), 1, Some(wanted)), Activation::Reject { cause: STATIC_ADDRESS_IN_USE });

    // SN-DEACTIVATE PDP CONTEXT DEMAND (table 28.32): deactivate all NSAPIs
    test.submit_message(uplink(1, |sdu| {
        sdu.write_bits(2, 4);
        sdu.write_bits(0, 8);
        sdu.write_bits(0, 1);
    }));
    test.run_stack(Some(1));
    test.dump_sinks();
    assert_eq!(activate(&mut test, other_ms(), 1, Some(wanted)), Activation::Accept { tia: TIA_STATIC, ipv4: wanted });
}

/// SN-DATA TRANSMIT REQUEST (table 28.30) or SN-RECONNECT with data to send (table 28.42): the MS
/// asks for a channel to send packet data on, for NSAPI 1.
fn uplink_channel_request(link_id: u32, sn_type: u64) -> SapMsg {
    uplink(link_id, |sdu| {
        sdu.write_bits(sn_type, 4);
        if sn_type == SN_RECONNECT {
            sdu.write_bits(1, 1); // Data to send
        }
        sdu.write_bits(1, 4); // NSAPI
        sdu.write_bits(0, 1); // Logical link status / Enhanced service
        sdu.write_bits(0, 1); // Enhanced service (request) / O-bit (reconnect)
        if sn_type != SN_RECONNECT {
            sdu.write_bits(0, 1); // O-bit
        }
    })
}

/// The SNDCP PDU of a downlink TL-DATA request, without the 3-bit MLE discriminator.
fn sn_pdu_bits(req: &tetra_saps::tla::TlaTlDataReqBl) -> String {
    let bits = req.tl_sdu.clone().dump_bin_unformatted();
    assert_eq!(&bits[..3], "100", "MLE discriminator SNDCP");
    bits[3..].to_string()
}

/// SN-UNITDATA carrying a plain-text WAP GET for the status page in an IPv4/UDP N-PDU.
fn uplink_wap_get(link_id: u32) -> SapMsg {
    let npdu = ip::build_ipv4_udp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 9200, 7, 32, b"GET /status.xhtml");
    uplink(link_id, |sdu| {
        sdu.write_bits(SN_UNITDATA, 4);
        sdu.write_bits(1, 4); // NSAPI
        sdu.write_bits(0, 4); // PCOMP
        sdu.write_bits(0, 4); // DCOMP
        for byte in npdu {
            sdu.write_bits(u64::from(byte), 8);
        }
    })
}

/// A WTP Invoke of the given class with a WSP PDU, from the browser of `address` to the gateway
fn uplink_wsp(address: TetraAddress, tid: u16, class: u8, wsp: &[u8]) -> SapMsg {
    let [high, low] = tid.to_be_bytes();
    let payload = [&[0x0a, high, low, 0x10 | class][..], wsp].concat();
    let npdu = ip::build_ipv4_udp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 9200, 7, 32, &payload);
    uplink_from(address, 1, |sdu| {
        sdu.write_bits(SN_UNITDATA, 4);
        sdu.write_bits(1, 4); // NSAPI
        sdu.write_bits(0, 4); // PCOMP
        sdu.write_bits(0, 4); // DCOMP
        for byte in npdu {
            sdu.write_bits(u64::from(byte), 8);
        }
    })
}

/// What the gateway answers to `request`: the UDP payload of its datagram, if it sends one
fn wap_answer(test: &mut ComponentTest, request: SapMsg) -> Option<Vec<u8>> {
    test.submit_message(request);
    test.run_stack(Some(1));
    let mut answers = test.dump_sinks().into_iter().filter_map(|m| match m.msg {
        SapMsgInner::TlaTlDataReqBl(req) => Some(sn_pdu_bits(&req)),
        _ => None,
    });
    let pdu = answers.next()?;
    assert!(answers.next().is_none(), "one answer at most");
    assert_eq!(&pdu[..16], "0100000100000000", "SN-UNITDATA, NSAPI 1, no compression");
    let npdu: Vec<u8> = (16..pdu.len()).step_by(8).map(|i| u8::from_str_radix(&pdu[i..i + 8], 2).unwrap()).collect();
    let ipv4 = ip::parse_ipv4(&npdu).unwrap();
    Some(ip::parse_udp(ipv4.payload).unwrap().payload.to_vec())
}

/// WSP Connect with the capabilities Client-SDU and Server-SDU of 327 680 octets
const WSP_CONNECT: [u8; 14] = [0x01, 0x10, 0x0a, 0x00, 0x04, 0x80, 0x94, 0x80, 0x00, 0x04, 0x81, 0x94, 0x80, 0x00];
/// WSP Resume of session 1, without capabilities
const WSP_RESUME: [u8; 3] = [0x09, 0x01, 0x00];
/// WSP Disconnect of session 1
const WSP_DISCONNECT: [u8; 2] = [0x05, 0x01];

/// WSP Get of the status page
fn wsp_get() -> Vec<u8> {
    [&[0x40, 13][..], b"/status.xhtml"].concat()
}

/// WTP Abort of the user (WAP-224-WTP table 17) with the reason DISCONNECT of WSP (WAP-230-WSP table
/// 35), for the transaction `tid`
fn abort(tid: u16) -> Option<Vec<u8>> {
    let [high, low] = (tid | 0x8000).to_be_bytes();
    Some(vec![0x21, high, low, 0xE1])
}

/// The start of a WTP Result with a WSP PDU
fn result(tid: u16, wsp: &[u8]) -> Vec<u8> {
    let [high, low] = (tid | 0x8000).to_be_bytes();
    [&[0x12, high, low][..], wsp].concat()
}

/// WAP-230-WSP clause 7.1.5: a browser that goes on with a session the station does not have, as
/// after a restart of the station, is told that it is gone. It then connects again.
#[test]
fn request_without_a_wsp_session_is_aborted() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c89, 2, &wsp_get())), abort(0x1c89));
    assert_eq!(wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8a, 2, &WSP_RESUME)), abort(0x1c8a));

    let reply = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8b, 2, &WSP_CONNECT)).unwrap();
    assert_eq!(reply[..5], result(0x1c8b, &[0x02, 0x01]), "ConnectReply with session 1");
    let page = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8c, 2, &wsp_get())).unwrap();
    assert_eq!(page[..5], result(0x1c8c, &[0x04, 0x20]), "Reply, OK");

    // The session of one MS is not that of another
    assert_eq!(wap_answer(&mut test, uplink_wsp(other_ms(), 0x0001, 2, &wsp_get())), abort(0x0001));
}

/// The session outlasts the PDP context: the browser resumes it under the next one.
#[test]
fn wsp_session_is_resumed_under_a_new_pdp_context() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN });
    wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8b, 2, &WSP_CONNECT)).expect("a ConnectReply");

    // SN-DEACTIVATE PDP CONTEXT DEMAND (table 28.32) for all NSAPIs, then a new context
    test.submit_message(uplink(1, |sdu| {
        sdu.write_bits(2, 4);
        sdu.write_bits(0, 8);
        sdu.write_bits(0, 1);
    }));
    test.run_stack(Some(1));
    test.dump_sinks();
    assert_eq!(activate(&mut test, ms_address(), 1, None), Activation::Accept { tia: TIA_DYNAMIC, ipv4: OWN });

    let resumed = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8c, 2, &WSP_RESUME));
    assert_eq!(resumed, Some(result(0x1c8c, &[0x04, 0x20, 0x00])), "Reply, OK, no headers");
    let page = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8d, 2, &wsp_get())).unwrap();
    assert_eq!(page[..5], result(0x1c8d, &[0x04, 0x20]), "Reply, OK");

    // A session with another number is none of the station
    assert_eq!(wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8e, 2, &[0x09, 0x02, 0x00])), abort(0x1c8e));
}

/// WSP Disconnect (WAP-230-WSP 8.2.2.4) ends the session; it is not answered.
#[test]
fn wsp_session_ends_with_the_disconnect_of_the_browser() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8b, 2, &WSP_CONNECT)).expect("a ConnectReply");
    assert_eq!(wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8c, 0, &WSP_DISCONNECT)), None);
    assert_eq!(wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8d, 2, &wsp_get())), abort(0x1c8d));
}

/// A browser of WAP 1 names WML and no XHTML in the Accept headers of its WSP Connect (WAP-230-WSP
/// appendix B.1.1: `80 94` is Accept: application/vnd.wap.wmlc). It gets the pages as WBXML
/// (WAP-192-WBXML clause 5), every other browser as XHTML, as before.
#[test]
fn browser_of_wap_1_gets_the_status_page_as_wml() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    // Capabilities as in WSP_CONNECT, then two octets of headers
    let connect = [&[0x01, 0x10, 0x0a, 0x02][..], &WSP_CONNECT[4..], &[0x80, 0x94]].concat();
    wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8b, 2, &connect)).expect("a ConnectReply");
    let reply = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8c, 2, &[0x40, 1, b'/'])).unwrap();
    // Reply, status 200, one octet of headers: the content type application/vnd.wap.wmlc
    assert_eq!(reply[..7], result(0x1c8c, &[0x04, 0x20, 0x01, 0x94]));
    // WBXML 1.1, WML 1.1, UTF-8, no string table; wml, card and p with content; an inline string
    assert_eq!(reply[7..15], [0x01, 0x04, 0x6A, 0x00, 0x7F, 0x67, 0x60, 0x03], "{:02x?}", &reply[7..]);
    assert!(String::from_utf8_lossy(&reply[15..]).starts_with("Welcome to "), "{:02x?}", &reply[7..]);
    assert!(reply.ends_with(&[0x01, 0x01, 0x01, 0x01]), "the link, p, card and wml end");
    // The sectors too, under whatever path
    let reply = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8d, 2, &wsp_get())).unwrap();
    assert_eq!(reply[..11], result(0x1c8d, &[0x04, 0x20, 0x01, 0x94, 0x01, 0x04, 0x6A, 0x00]));

    // A request that names WML as text gets that, with its prologue (WAP-191-WML clause 11.1)
    let get = [&[0x40, 1, b'/'][..], &[0x80, 0x88]].concat();
    let reply = wap_answer(&mut test, uplink_wsp(ms_address(), 0x1c8e, 2, &get)).unwrap();
    assert_eq!(reply[..7], result(0x1c8e, &[0x04, 0x20, 0x01, 0x88]));
    let deck = String::from_utf8(reply[7..].to_vec()).unwrap();
    assert!(deck.starts_with("<?xml version=\"1.0\"?><!DOCTYPE wml PUBLIC") && deck.ends_with("</p></card></wml>"), "{deck}");

    // Another radio, whose browser names no markup: XHTML
    let other = TetraAddress { ssi: 2065023, ..ms_address() };
    wap_answer(&mut test, uplink_wsp(other, 0x1c8b, 2, &WSP_CONNECT)).expect("a ConnectReply");
    let reply = wap_answer(&mut test, uplink_wsp(other, 0x1c8c, 2, &[0x40, 1, b'/'])).unwrap();
    assert_eq!(reply[..7], result(0x1c8c, &[0x04, 0x20, 0x01, 0xC5]));
    assert!(reply[7..].starts_with(b"<html><body>Welcome to "));
}

/// The MS's LLC acknowledgement of a downlink BL-DATA, as the MAC delivers it to LLC. LLC sends one
/// acknowledged message per MS at a time, so nothing further goes out until this arrives.
fn uplink_bl_ack(nr: u8, link_id: u32) -> SapMsg {
    let mut pdu = BitBuffer::new_autoexpand(8);
    BlAck { has_fcs: false, nr }.to_bitbuf(&mut pdu);
    pdu.seek(0);
    SapMsg {
        sap: Sap::TmaSap,
        src: TetraEntity::Umac,
        dest: TetraEntity::Llc,
        msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
            carrier_num: MAIN_CARRIER,
            pdu: Some(pdu),
            main_address: ms_address(),
            scrambling_code: 0,
            link_id,
            endpoint_id: 0,
            new_endpoint_id: None,
            css_endpoint_id: None,
            air_interface_encryption: 0,
            chan_change_response_req: false,
            chan_change_handle: None,
            chan_info: None,
        }),
    }
}

/// Every downlink slot the MAC handed to the (sink) LMAC since the last call.
fn downlink_slots(test: &mut ComponentTest) -> Vec<TmvUnitdataReqSlot> {
    test.dump_sinks()
        .into_iter()
        .flat_map(|m| match m.msg {
            SapMsgInner::TmvUnitdataReq(slot) => vec![slot],
            SapMsgInner::TmvUnitdataReqSlots(slots) => slots.slots,
            _ => vec![],
        })
        .collect()
}

/// The MAC-RESOURCE addressed to `addr` in this block, if the block starts with one.
fn mac_resource_for(block: &Option<TmvUnitdataReq>, addr: TetraAddress) -> Option<MacResource> {
    let mut mac_block = block.as_ref()?.mac_block.clone();
    // Broadcast and MAC-FRAG blocks share the slot; only type 0 is a MAC-RESOURCE.
    let mut peek = mac_block.clone();
    if peek.read_field(2, "mac_pdu_type").map(|t| t != 0).unwrap_or(true) {
        return None;
    }
    let pdu = MacResource::from_bitbuf(&mut mac_block).ok()?;
    // The air format carries no address subtype: compare the SSI value only.
    (pdu.addr.map(|a| a.ssi) == Some(addr.ssi)).then_some(pdu)
}

/// The timeslots on which a MAC-RESOURCE for the test MS went out, with and without a channel
/// allocation.
fn ms_resource_timeslots(slots: &[TmvUnitdataReqSlot]) -> (Vec<u8>, Vec<u8>) {
    let (mut with_alloc, mut without_alloc) = (vec![], vec![]);
    for slot in slots {
        for block in [&slot.blk1, &slot.blk2] {
            if let Some(pdu) = mac_resource_for(block, ms_address()) {
                if pdu.chan_alloc_element.is_some() {
                    with_alloc.push(slot.ts.t);
                } else {
                    without_alloc.push(slot.ts.t);
                }
            }
        }
    }
    (with_alloc, without_alloc)
}

fn aach(slot: &TmvUnitdataReqSlot) -> AccessAssign {
    let mut bbk = slot.bbk.as_ref().expect("every slot carries an AACH").mac_block.clone();
    AccessAssign::from_bitbuf(&mut bbk).expect("AACH should parse")
}

/// Both ways an MS asks for a packet data channel get one: a transmit request, and a reconnect
/// after it changed cell with data outstanding (the handover case).
#[test]
fn channel_requests_are_answered_with_the_packet_data_channel() {
    debug::setup_logging_verbose();

    for sn_type in [SN_DATA_TRANSMIT_REQUEST, SN_RECONNECT] {
        let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
        test.submit_message(uplink_channel_request(1, sn_type));
        test.run_stack(Some(1));

        let reqs: Vec<_> = test
            .dump_sinks()
            .into_iter()
            .filter_map(|m| match m.msg {
                SapMsgInner::TlaTlDataReqBl(req) => Some(req),
                _ => None,
            })
            .collect();
        assert_eq!(reqs.len(), 1, "SN type {sn_type}: one SN-DATA TRANSMIT RESPONSE expected");
        let alloc = reqs[0].chan_alloc.as_ref().expect("the response assigns a channel");
        assert_eq!(alloc.alloc_type, ChanAllocType::Replace);
        assert!(alloc.usage.is_none(), "a control channel carries no traffic usage marker");
        let mut expected = [false; 4];
        expected[PDCH_TS as usize - 1] = true;
        assert_eq!(alloc.timeslots, expected);
        // Table 28.31: SN-DATA TRANSMIT RESPONSE, NSAPI 1, Accept/Reject = 1 (accepted), O-bit 0.
        assert_eq!(sn_pdu_bits(&reqs[0]), "0111".to_string() + "0001" + "1" + "0", "SN type {sn_type}");
    }
}

/// While a call has the timeslot of the packet data channel, the request is rejected for lack of
/// resources (clause 28.3.5.1), so that the MS does not wait for a channel it cannot get.
#[test]
fn channel_requests_are_rejected_while_a_call_has_the_timeslot() {
    for sn_type in [SN_DATA_TRANSMIT_REQUEST, SN_RECONNECT] {
        let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
        let answer = |test: &mut ComponentTest| {
            test.submit_message(uplink_channel_request(1, sn_type));
            test.run_stack(Some(1));
            let mut reqs = test.dump_sinks().into_iter().filter_map(|m| match m.msg {
                SapMsgInner::TlaTlDataReqBl(req) => Some(req),
                _ => None,
            });
            let req = reqs.next().expect("the request is answered");
            assert!(reqs.next().is_none(), "SN type {sn_type}: one answer");
            (sn_pdu_bits(&req), req.chan_alloc.is_some())
        };

        test.config.state_write().timeslot_alloc.reserve(TimeslotOwner::Brew, PDCH_TS).unwrap();
        // Table 28.44: Accept/Reject = 0. Table 28.125: cause 2, system resources not available.
        assert_eq!(answer(&mut test), ("0111".to_string() + "0001" + "0" + "00000010" + "0", false), "SN type {sn_type}");

        test.config.state_write().timeslot_alloc.release(TimeslotOwner::Brew, PDCH_TS).unwrap();
        assert_eq!(answer(&mut test), ("0111".to_string() + "0001" + "1" + "0", true), "SN type {sn_type}, after the call");
    }
}

/// An SN-RECONNECT with no data to send expects no response (table 28.42, clause 28.4.4.13).
#[test]
fn reconnect_without_data_gets_no_response() {
    let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
    test.submit_message(uplink(1, |sdu| {
        sdu.write_bits(SN_RECONNECT, 4);
        sdu.write_bits(0, 1); // Data to send = 0, so no NSAPI
        sdu.write_bits(0, 1); // Enhanced service
        sdu.write_bits(0, 1); // O-bit
    }));
    test.run_stack(Some(1));
    assert!(test.dump_sinks().into_iter().all(|m| !matches!(m.msg, SapMsgInner::TlaTlDataReqBl(_))));
}

/// The SwMI answers an SN-END OF DATA with an SN-END OF DATA that takes the MS back to common
/// control (clause 28.2.4.7), but not when the MS indicated immediate service change.
#[test]
fn end_of_data_is_answered_with_end_of_data() {
    for (isc, answered) in [(0, true), (1, false)] {
        let mut test = wap_stack(vec![TetraEntity::Sndcp], vec![TetraEntity::Llc]);
        test.submit_message(uplink(1, |sdu| {
            sdu.write_bits(8, 4); // SN-END OF DATA
            sdu.write_bits(isc, 1); // Immediate service change
            sdu.write_bits(0, 1); // O-bit
        }));
        test.run_stack(Some(1));
        let reqs: Vec<_> = test
            .dump_sinks()
            .into_iter()
            .filter_map(|m| match m.msg {
                SapMsgInner::TlaTlDataReqBl(req) => Some(req),
                _ => None,
            })
            .collect();
        if !answered {
            assert!(reqs.is_empty(), "no answer with immediate service change");
            continue;
        }
        assert_eq!(reqs.len(), 1);
        assert_eq!(sn_pdu_bits(&reqs[0]), "1000".to_string() + "0" + "0");
        let alloc = reqs[0].chan_alloc.as_ref().expect("the answer releases the channel");
        assert_eq!(alloc.alloc_type, ChanAllocType::QuitAndGo);
    }
}

/// The whole packet data path down to the air interface. Once the MS has been moved to the packet
/// data channel it no longer listens to the MCCH, so the channel must be advertised as assigned
/// control and the WAP response must go out there.
#[test]
fn wap_response_reaches_the_ms_on_its_packet_data_channel() {
    debug::setup_logging_verbose();
    let mut test = wap_stack(vec![TetraEntity::Sndcp, TetraEntity::Llc, TetraEntity::Umac], vec![TetraEntity::Lmac]);

    // Before any packet data the slot is idle.
    test.run_stack(Some(8));
    let idle = downlink_slots(&mut test);
    assert!(
        idle.iter().filter(|s| s.ts.t == PDCH_TS && s.ts.f != 18).all(|s| aach(s).dl_usage == AccessAssignDlUsage::Unallocated),
        "the PDCH slot starts out unallocated"
    );

    // The MS asks for a channel on the MCCH: the allocation goes out there, where the MS still is.
    test.submit_message(uplink_channel_request(1, SN_DATA_TRANSMIT_REQUEST));
    test.run_stack(Some(16));
    let slots = downlink_slots(&mut test);
    let (with_alloc, _) = ms_resource_timeslots(&slots);
    assert!(!with_alloc.is_empty(), "the channel allocation was transmitted");
    assert!(with_alloc.iter().all(|&t| t == 1), "the allocation goes out on the MCCH, got ts {with_alloc:?}");

    // From then on the slot is an assigned control channel the MS can random-access on.
    test.run_stack(Some(8));
    let slots = downlink_slots(&mut test);
    let pdch_slots: Vec<_> = slots.iter().filter(|s| s.ts.t == PDCH_TS && s.ts.f != 18).collect();
    assert!(!pdch_slots.is_empty());
    for slot in pdch_slots {
        let aach = aach(slot);
        assert_eq!(aach.dl_usage, AccessAssignDlUsage::AssignedControl, "at {}", slot.ts);
        assert_eq!(aach.ul_usage, AccessAssignUlUsage::AssignedOnly, "at {}", slot.ts);
    }

    // The MS acknowledges the allocation from its new channel.
    test.submit_message(uplink_bl_ack(0, u32::from(PDCH_TS)));
    test.run_stack(Some(4));
    downlink_slots(&mut test);

    // The WAP request arrives with no link (as an unacknowledged uplink does). The response must
    // still follow the MS to the packet data channel, never the MCCH.
    test.submit_message(uplink_wap_get(0));
    test.run_stack(Some(24));
    let slots = downlink_slots(&mut test);
    let (_, without_alloc) = ms_resource_timeslots(&slots);
    assert!(!without_alloc.is_empty(), "the WAP response was transmitted");
    assert!(
        without_alloc.iter().all(|&t| t == PDCH_TS),
        "the WAP response goes out on the packet data channel, got ts {without_alloc:?}"
    );
}
