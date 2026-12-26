#![allow(unused)]
use tetra_core::{BitBuffer, EndpointId, LinkId, TetraAddress, Todo, TxReporter};

use crate::lcmc::fields::chan_alloc_req::CmceChanAllocReq;

#[derive(Debug, Clone)]
pub struct TlCancelReq {
    pub handle: Todo,
}

/// Clause 20.3.5.1.1, advanced link
/// TL-CANCEL request for every TL-SDU that waits for this MS or is on its way to it.
#[derive(Debug, Clone)]
pub struct TlaTlCancelReqAl {
    pub main_address: TetraAddress,
}

/// advanced link
#[derive(Debug, Clone)]
pub struct TlConnectReq {
    // address_type: Todo,
    main_address: Todo,
    scrambling_code: Todo,
    link_id: LinkId,
    endpoint_id: EndpointId,
    pdu_prio: Todo,
    stealing_permission: bool,
    subscriber_class: Todo,
    qos: Todo,
    al_service: Todo,
    air_interface_encryption: Todo,
    req_handle: Todo,
    setup_report: Todo,
}
/// advanced link
#[derive(Debug, Clone)]
pub struct TlConnectInd {
    // address_type: Todo,
    main_address: Todo,
    scrambling_code: Todo,
    link_id: LinkId,
    endpoint_id: EndpointId,
    new_endpoint_id: Option<Todo>,
    css_endpoint_id: Option<Todo>,
    qos: Todo,
    al_service: Todo,
    air_interface_encryption: Todo,
    chan_change_resp_req: bool,
    chan_change_handle: Option<Todo>,
    chan_info: Option<Todo>,
    req_handle: Todo,
    setup_report: Todo,
}
/// advanced link
#[derive(Debug, Clone)]
pub struct TlConnectResp {
    // address_type: Todo,
    main_address: Todo,
    scrambling_code: Todo,
    link_id: LinkId,
    endpoint_id: EndpointId,
    pdu_prio: Todo,
    stealing_permission: bool,
    subscriber_class: Todo,
    qos: Todo,
    al_service: Todo,
    air_interface_encryption: Todo,
    req_handle: Todo,
    setup_report: Todo,
}
/// advanced link
#[derive(Debug, Clone)]
pub struct TlConnectConf {
    // address_type: Todo,
    main_address: Todo,
    scrambling_code: Todo,
    link_id: LinkId,
    endpoint_id: EndpointId,
    new_endpoint_id: Option<Todo>,
    css_endpoint_id: Option<Todo>,
    qos: Todo,
    al_service: Todo,
    air_interface_encryption: Todo,
    chan_change_resp_req: bool,
    chan_change_handle: Option<Todo>,
    chan_info: Option<Todo>,
    req_handle: Todo,
    setup_report: Todo,
}

/// Clause 20.3.5.1.3
/// TL-DATA request for the advanced link: this primitive shall be used by the layer 2 service user to request
/// transmission of a TL-SDU. An MS has at most one advanced link here (the original, acknowledged one), so its
/// address is enough to name the link.
#[derive(Debug, Clone)]
pub struct TlaTlDataReqAl {
    pub main_address: TetraAddress,
    pub tl_sdu: BitBuffer,
    pub air_interface_encryption: Option<Todo>,

    // Custom field for BS stack:
    /// Tells what becomes of the TL-SDU, in place of TL-DATA confirm and TL-REPORT indication:
    /// transmitted, then acknowledged or lost; discarded if the MS has not received it completely once.
    pub tx_reporter: Option<TxReporter>,
}

/// Clause 20.3.5.1.3
/// TL-DATA indication for the advanced link: this primitive shall be used by the layer 2 to deliver the received
/// TL-SDU to the layer 2 service user.
#[derive(Debug, Clone)]
pub struct TlaTlDataIndAl {
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub tl_sdu: BitBuffer,
    pub air_interface_encryption: Todo,

    // Custom field for BS stack:
    /// What a TL-SDU to this MS may hold on the link, without its FCS (N.271, set at the link set-up)
    pub max_tl_sdu_octets: usize,
}

/// Clause 20.3.5.1.4
/// TL-DATA request: this primitive shall be used by the layer 2 service user to request transmission of a TL-SDU. The
// TL-SDU will be acknowledged by the peer entity.
#[derive(Debug, Clone)]
pub struct TlaTlDataReqBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub tl_sdu: BitBuffer,
    // pub scrambling_code: u32, // TODO FIXME: according to the spec, should be there, but why do we need to provide this?
    // pub pdu_prio: Todo, // Optional feature
    pub stealing_permission: bool,
    pub subscriber_class: Todo,
    pub fcs_flag: bool,
    pub air_interface_encryption: Option<Todo>,
    pub stealing_repeats_flag: Option<bool>,
    pub data_class_info: Option<Todo>,
    pub req_handle: Todo,
    pub graceful_degradation: Option<Todo>,

    // Custom fields for BS stack:
    /// Optional Channel Allocation Request that may be included by CMCE
    pub chan_alloc: Option<CmceChanAllocReq>,
    /// Carrier and timeslot of the traffic channel to steal from when `stealing_permission` is set
    /// and the addressed MS is on that assigned channel. Without it, the stealing timeslot comes
    /// from `chan_alloc`.
    pub stealing_slot: Option<(u16, u8)>,

    /// Optional TxReporter that may be included to track transmission and optionally, acknowledgement
    pub tx_reporter: Option<TxReporter>,
}

/// Clause 20.3.5.1.4
/// TL-DATA indication: this primitive shall be used by the layer 2 to deliver the received TL-SDU to the layer 2 service
// user.
#[derive(Debug, Clone)]
pub struct TlaTlDataIndBl {
    /// Transmission receipt of the LLC ACK for this received SDU, if acknowledged.
    pub rx_ack: Option<tetra_core::tx_receipt::RxAck>,
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub new_endpoint_id: Option<EndpointId>,
    pub css_endpoint_id: Option<EndpointId>,
    pub tl_sdu: Option<BitBuffer>,
    pub scrambling_code: u32,
    pub fcs_flag: bool,
    pub air_interface_encryption: Todo,
    pub chan_change_resp_req: bool,
    pub chan_change_handle: Option<Todo>,
    pub chan_info: Option<Todo>,
    pub req_handle: Todo,
}

/// Clause 20.3.5.1.4
/// TL-DATA response: this primitive shall be used by the layer 2 service user to respond to the previous TL-DATA
// indication primitive. The TL-DATA response primitive may contain a TL-SDU. That TL-SDU will be sent without an
// explicit acknowledgement from the peer entity.
#[derive(Debug, Clone)]
pub struct TlDataRespBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub tl_sdu: BitBuffer,
    pub scrambling_code: Todo,
    pub pdu_prio: Todo,
    pub stealing_permission: bool,
    pub subscriber_class: Todo,
    pub fcs_flag: bool,
    pub air_interface_encryption: Todo,
    pub stealing_repeats_flag: Option<bool>,
    pub data_class_info: Option<Todo>,
    pub req_handle: Todo,
}

/// Clause 20.3.5.1.4
// TL-DATA confirm: this primitive shall be used by the layer 2 to inform the layer 2 service user that it has completed
// successfully the transmission of the requested TL-SDU. Depending on the availability of the response primitive at the
// peer entity before transmission of the acknowledgement, the confirm primitive may or may not carry a TL-SDU.
#[derive(Debug, Clone)]
pub struct TlDataConfBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub new_endpoint_id: Option<Todo>,
    pub css_endpoint_id: Option<Todo>,
    pub tl_sdu: Option<BitBuffer>,
    pub scrambling_code: Todo,
    pub fcs_flag: bool,
    pub air_interface_encryption: Todo,
    pub chan_change_resp_req: bool,
    pub chan_change_handle: Option<Todo>,
    pub chan_info: Option<Todo>,
    pub req_handle: Todo,
    pub report: Todo,
}

/// Advanced link only
#[derive(Debug, Clone)]
pub struct TlDisconnectReq;
/// Advanced link only
#[derive(Debug, Clone)]
pub struct TlDisconnectInd;
/// Advanced link only
#[derive(Debug, Clone)]
pub struct TlDisconnectConf;

/// Clause 20.3.5.1.5a, advanced link, BS only
/// TL-RECEIVE indication: this primitive shall be used by the layer 2 to report to the layer 2 service user that the
/// reception of a TL-SDU has started or is ongoing on the layer 2.
#[derive(Debug, Clone)]
pub struct TlaTlReceiveInd {
    pub main_address: TetraAddress,
    pub endpoint_id: EndpointId,
}

// advanced link
#[derive(Debug, Clone)]
pub struct TlReleaseReq {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
}
#[derive(Debug, Clone)]
pub struct TlReleaseInd {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: Option<Todo>,
    pub endpoint_id: EndpointId,
}

/// advanced link
#[derive(Debug, Clone)]
pub struct TlReconnectReq;
/// advanced link
#[derive(Debug, Clone)]
pub struct TlReconnectResp;

// pub enum TlaReport {
//     /// Confirm handle to the request
//     ConfirmHandle,

// }

#[derive(Debug, Clone)]
pub struct TlaTlReportInd {
    pub req_handle: Option<Todo>,
    pub report: Todo,
    pub chan_change_resp_req: Option<bool>,
    pub chan_change_handle: Option<Todo>,
    pub chan_info: Option<Todo>,
    pub endpoint_id: Option<Todo>,
}

/// Clause 20.3.5.1.9
/// TL-UNITDATA request: this primitive shall be used in the unacknowledged data transfer service by the layer 2
/// service user to request layer 2 to transmit a TL-SDU.
#[derive(Debug, Clone)]
pub struct TlaTlUnitdataReqBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub tl_sdu: BitBuffer,
    // pub scrambling_code: Todo, // TODO FIXME reintroduce in MLE for sysinfo/sync
    // pub pdu_prio: Todo,
    pub stealing_permission: bool,
    pub subscriber_class: Todo,
    pub fcs_flag: bool,
    pub air_interface_encryption: Option<Todo>,
    // pub data_prio: Todo,
    pub packet_data_flag: bool,
    pub n_tlsdu_repeats: u8, // TODO check data type and purpose
    // pub scheduled_data_status: Todo,
    // pub max_schedule_interval: Option<Todo>,
    pub data_class_info: Option<Todo>,
    pub req_handle: Todo,

    // Custom fields for BS stack:
    /// Optional Channel Allocation Request that may be included by CMCE
    pub chan_alloc: Option<CmceChanAllocReq>,
    /// Carrier and timeslot of the traffic channel to steal from when `stealing_permission` is set
    /// and the addressed MS is on that assigned channel. Without it, the stealing timeslot comes
    /// from `chan_alloc`.
    pub stealing_slot: Option<(u16, u8)>,

    /// Optional TxReporter that may be included to track transmission and optionally, acknowledgement
    pub tx_reporter: Option<TxReporter>,
}

/// Clause 20.3.5.1.9
/// TL-UNITDATA indication: this primitive shall be used in the unacknowledged data transfer service to deliver
/// the received TL-SDU to the layer 2 service user.
#[derive(Debug, Clone)]
pub struct TlaTlUnitdataIndBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub new_endpoint_id: Option<EndpointId>,
    pub css_endpoint_id: Option<EndpointId>,
    pub tl_sdu: Option<BitBuffer>,
    pub scrambling_code: u32,
    pub fcs_flag: bool,
    pub air_interface_encryption: Todo,
    pub chan_change_resp_req: bool,
    pub chan_change_handle: Option<Todo>,
    pub chan_info: Option<Todo>,
    pub report: Option<Todo>,
}

/// Clause 20.3.5.1.9, optional
/// TL-UNITDATA confirm: this primitive may be used in the unacknowledged data transfer service to indicate
/// completion of sending of the requested TL-SDU.
#[derive(Debug, Clone)]
pub struct TlUnitdataConfBl {
    // pub address_type: Todo,
    pub main_address: TetraAddress,
    pub link_id: LinkId,
    pub endpoint_id: EndpointId,
    pub req_handle: Todo,
    pub report: Option<Todo>,
}

/// Advanced link
#[derive(Debug, Clone)]
pub struct TlUnitdataReqAl;
/// Advanced link
#[derive(Debug, Clone)]
pub struct TlUnitdataIndAl;
/// Advanced link, optional?
#[derive(Debug, Clone)]
pub struct TlUnitdataConfAl;
