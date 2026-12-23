#![allow(dead_code)]

pub mod aie;
pub mod auto_link;
pub mod live_link;
pub mod config_reload;
pub mod network_swap;
pub mod live_cells;
pub mod cmce;
pub mod entity_trait;
pub mod llc;
pub mod lmac;
pub mod messagerouter;
pub mod mle;
pub mod mm;
pub mod packet_data;
pub mod phy;
pub mod sndcp;
pub mod radio_directory;
pub mod sds_e2ee;
pub mod umac;

pub mod network;

#[cfg(feature = "asterisk")]
pub mod net_asterisk;
pub mod net_brew;
pub mod net_lst_dispatch;
pub mod net_control;
pub mod net_dapnet;
pub mod net_dashboard;
pub mod net_geoalarm;
pub mod net_site;
pub mod net_snom;
pub mod net_telegram;
pub mod net_telemetry;

pub mod backlight;
pub mod cell_context;
pub mod health;
pub mod host_network;
pub mod rf_status;
pub mod rssi_reference;
pub mod service_control;
pub mod sys_telemetry;
pub mod system_ip;
pub mod tpg2200;
pub mod wifi;
pub mod wireguard;

// Re-export commonly used items from router
pub use entity_trait::TetraEntityTrait;
pub use messagerouter::{MessagePrio, MessageQueue, MessageRouter, RouterCommand, RouterMailbox};
