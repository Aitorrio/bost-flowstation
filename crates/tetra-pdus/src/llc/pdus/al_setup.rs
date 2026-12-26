use core::fmt;

use tetra_core::BitBuffer;
use tetra_core::pdu_parse_error::*;
use tetra_core::{expect_pdu_type, let_field};

use crate::llc::enums::al_setup_report::AlSetupReport;
use crate::llc::enums::llc_pdu_type::LlcPduType;

/// "Data transfer throughput" value 110: no information about radio resources (connection width 0)
/// or an unspecified phase modulation connection (connection width 1).
pub const AL_THROUGHPUT_UNSPECIFIED: u8 = 0b110;

/// TL-SDU window size (N.272, or N.281 for the unacknowledged service) and the elements that only
/// an augmented AL-SETUP carries (table 21.23, notes 7 to 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlWindow {
    /// The two bit element: 1 to 3 TL-SDUs, original advanced link
    Original(u8),
    /// Augmented AL-SETUP for the original advanced link: 1 to 3 TL-SDUs
    AugmentedOriginal { size: u8, reserved: u8 },
    /// Augmented AL-SETUP for an extended advanced link: 1 to 15 TL-SDUs
    AugmentedExtended { size: u8, reserved: u8 },
}

impl AlWindow {
    /// Window size in TL-SDUs
    pub fn size(&self) -> u8 {
        match self {
            AlWindow::Original(size) | AlWindow::AugmentedOriginal { size, .. } | AlWindow::AugmentedExtended { size, .. } => *size,
        }
    }

    pub fn is_extended(&self) -> bool {
        matches!(self, AlWindow::AugmentedExtended { .. })
    }
}

/// Clause 21.2.3.5 AL-SETUP
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlSetup {
    /// 1 bit, acknowledged or unacknowledged service
    pub acknowledged: bool,
    /// 2 bits, N.261: 0 is advanced link number 1
    pub link_number: u8,
    /// 3 bits, N.271: maximum TL-SDU length including the FCS, 0 = 32 octets to 7 = 4 096 octets
    pub max_tl_sdu_len: u8,
    /// 1 bit, "Connection width" 1, together with the number of timeslots (2 bits, 0 is 1 timeslot)
    /// on the uplink, or on uplink and downlink. `None` is "Connection width" 0.
    pub timeslots: Option<u8>,
    /// 1 bit, "Advanced link symmetry" 1, together with the number of timeslots (2 bits) on the
    /// downlink. Only with "Connection width" 1. `None` is a symmetric advanced link.
    pub timeslots_dl: Option<u8>,
    /// 3 bits, mean data transfer throughput: 0 = network dependent minimum, 1 = 1/32 to
    /// 5 = 1/2 of maximum, 6 = see `AL_THROUGHPUT_UNSPECIFIED`, 7 = maximum
    pub throughput: u8,
    /// 2 bits, and a further 6 or 8 in an augmented AL-SETUP
    pub window: AlWindow,
    /// 3 bits, N.273 TL-SDU retransmissions (N.282 repetitions for the unacknowledged service)
    pub max_sdu_retransmissions: u8,
    /// 4 bits, N.274
    pub max_segment_retransmissions: u8,
    /// 3 bits
    pub report: AlSetupReport,
    /// 8 bits, N(S), only for the unacknowledged service
    pub ns: Option<u8>,
}

impl AlSetup {
    /// N.271 in octets
    pub fn max_tl_sdu_octets(&self) -> usize {
        32 << self.max_tl_sdu_len
    }

    pub fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, pdu_type, 4);
        expect_pdu_type!(pdu_type, LlcPduType::AlSetup)?;

        let_field!(buf, service, 1);
        let acknowledged = service == 1;
        let_field!(buf, link_number, 2);
        let_field!(buf, max_tl_sdu_len, 3);
        let_field!(buf, connection_width, 1);
        let_field!(buf, symmetry, 1);

        // Note 1: present when "Connection width" is 1
        let timeslots = if connection_width == 1 {
            let_field!(buf, timeslots, 2);
            Some(timeslots as u8)
        } else {
            None
        };
        // Note 2: present when "Connection width" and "Advanced link symmetry" are 1
        let timeslots_dl = if connection_width == 1 && symmetry == 1 {
            let_field!(buf, timeslots_dl, 2);
            Some(timeslots_dl as u8)
        } else {
            None
        };

        let_field!(buf, throughput, 3);
        let_field!(buf, window_size, 2);
        let_field!(buf, max_sdu_retransmissions, 3);
        let_field!(buf, max_segment_retransmissions, 4);
        let_field!(buf, setup_report, 3);
        let report = AlSetupReport::try_from(setup_report).map_err(|_| PduParseErr::InvalidValue {
            field: "setup_report",
            value: setup_report,
        })?;

        // Note 6: present for the unacknowledged service
        let ns = if acknowledged {
            None
        } else {
            let_field!(buf, ns, 8);
            Some(ns as u8)
        };

        let window = if window_size != 0 {
            AlWindow::Original(window_size as u8)
        } else {
            let_field!(buf, advanced_link_type, 1);
            let_field!(buf, augmented_window_size, if advanced_link_type == 0 { 2 } else { 4 });
            if augmented_window_size == 0 {
                // Reserved in both forms
                return Err(PduParseErr::InvalidValue {
                    field: "augmented_window_size",
                    value: augmented_window_size,
                });
            }
            let_field!(buf, reserved, 3);
            let (size, reserved) = (augmented_window_size as u8, reserved as u8);
            if advanced_link_type == 0 {
                AlWindow::AugmentedOriginal { size, reserved }
            } else {
                AlWindow::AugmentedExtended { size, reserved }
            }
        };

        Ok(AlSetup {
            acknowledged,
            link_number: link_number as u8,
            max_tl_sdu_len: max_tl_sdu_len as u8,
            timeslots,
            timeslots_dl,
            throughput: throughput as u8,
            window,
            max_sdu_retransmissions: max_sdu_retransmissions as u8,
            max_segment_retransmissions: max_segment_retransmissions as u8,
            report,
            ns,
        })
    }

    pub fn to_bitbuf(&self, buf: &mut BitBuffer) {
        buf.write_bits(LlcPduType::AlSetup.into_raw(), 4);
        buf.write_bits(self.acknowledged as u64, 1);
        buf.write_bits(self.link_number as u64, 2);
        buf.write_bits(self.max_tl_sdu_len as u64, 3);
        buf.write_bits(self.timeslots.is_some() as u64, 1);
        let timeslots_dl = self.timeslots.and(self.timeslots_dl);
        buf.write_bits(timeslots_dl.is_some() as u64, 1);
        if let Some(timeslots) = self.timeslots {
            buf.write_bits(timeslots as u64, 2);
        }
        if let Some(timeslots_dl) = timeslots_dl {
            buf.write_bits(timeslots_dl as u64, 2);
        }
        buf.write_bits(self.throughput as u64, 3);
        match self.window {
            AlWindow::Original(size) => buf.write_bits(size as u64, 2),
            _ => buf.write_bits(0, 2),
        }
        buf.write_bits(self.max_sdu_retransmissions as u64, 3);
        buf.write_bits(self.max_segment_retransmissions as u64, 4);
        buf.write_bits(self.report.into_raw(), 3);
        if !self.acknowledged {
            buf.write_bits(self.ns.unwrap_or(0) as u64, 8);
        }
        match self.window {
            AlWindow::Original(_) => {}
            AlWindow::AugmentedOriginal { size, reserved } => {
                buf.write_bits(0, 1);
                buf.write_bits(size as u64, 2);
                buf.write_bits(reserved as u64, 3);
            }
            AlWindow::AugmentedExtended { size, reserved } => {
                buf.write_bits(1, 1);
                buf.write_bits(size as u64, 4);
                buf.write_bits(reserved as u64, 3);
            }
        }
    }
}

impl fmt::Display for AlSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "al_setup {{ report: {}, acknowledged: {}, link: {}, max_tl_sdu: {} octets, timeslots: {:?}/{:?}, throughput: {}, window: {:?}, n273: {}, n274: {}, ns: {:?} }}",
            self.report,
            self.acknowledged,
            self.link_number + 1,
            self.max_tl_sdu_octets(),
            self.timeslots.map(|n| n + 1),
            self.timeslots_dl.map(|n| n + 1),
            self.throughput,
            self.window,
            self.max_sdu_retransmissions,
            self.max_segment_retransmissions,
            self.ns
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(pdu: &AlSetup) -> String {
        let mut buf = BitBuffer::new_autoexpand(32);
        pdu.to_bitbuf(&mut buf);
        buf.seek(0);
        let parsed = AlSetup::from_bitbuf(&mut buf).expect("AL-SETUP should parse");
        assert_eq!(&parsed, pdu);
        assert_eq!(buf.get_len_remaining(), 0, "all bits belong to an element");
        buf.to_bitstr()
    }

    /// The AL-SETUP a Motorola terminal sends when it arrives on the packet data channel, as
    /// received over the air, and the answer clause 22.3.3.1.2 a) asks for: the same parameters
    /// with the report "success".
    #[test]
    fn al_setup_from_a_terminal_and_its_answer() {
        let mut buf = BitBuffer::from_bitstr("100010011000111110000011001");
        let mut pdu = AlSetup::from_bitbuf(&mut buf).expect("AL-SETUP should parse");
        assert_eq!(buf.get_len_remaining(), 0);
        assert_eq!(
            pdu,
            AlSetup {
                acknowledged: true,
                link_number: 0,
                max_tl_sdu_len: 6,
                timeslots: None,
                timeslots_dl: None,
                throughput: 7,
                window: AlWindow::Original(3),
                max_sdu_retransmissions: 0,
                max_segment_retransmissions: 3,
                report: AlSetupReport::ServiceDefinition,
                ns: None,
            }
        );
        assert_eq!(pdu.max_tl_sdu_octets(), 2048);

        pdu.report = AlSetupReport::Success;
        assert_eq!(round_trip(&pdu), "100010011000111110000011000");
    }

    #[test]
    fn al_setup_conditional_elements() {
        let base = AlSetup {
            acknowledged: true,
            link_number: 2,
            max_tl_sdu_len: 7,
            timeslots: Some(3),
            timeslots_dl: None,
            throughput: 5,
            window: AlWindow::Original(1),
            max_sdu_retransmissions: 7,
            max_segment_retransmissions: 15,
            report: AlSetupReport::ServiceChange,
            ns: None,
        };
        // Type, service, link, N.271, width, symmetry, timeslots, throughput, window, N.273, N.274, report
        let expected = |service: &str, symmetry_and_timeslots: &str, window: &str, rest: &str| {
            [
                "1000",
                service,
                "10",
                "111",
                "1",
                symmetry_and_timeslots,
                "101",
                window,
                "111",
                "1111",
                "010",
                rest,
            ]
            .concat()
        };
        // Symmetric multislot connection: one timeslot element
        assert_eq!(round_trip(&base), expected("1", "011", "01", ""));
        // Asymmetric: uplink and downlink
        assert_eq!(
            round_trip(&AlSetup {
                timeslots_dl: Some(1),
                ..base.clone()
            }),
            expected("1", "11101", "01", "")
        );
        // Unacknowledged service: N(S) after the report
        assert_eq!(
            round_trip(&AlSetup {
                acknowledged: false,
                ns: Some(0xA5),
                ..base.clone()
            }),
            expected("0", "011", "01", "10100101")
        );
        // Augmented forms: window element 00, then the type of link, the window and 3 reserved bits
        assert_eq!(
            round_trip(&AlSetup {
                window: AlWindow::AugmentedOriginal { size: 2, reserved: 0 },
                ..base.clone()
            }),
            expected("1", "011", "00", "010000")
        );
        assert_eq!(
            round_trip(&AlSetup {
                window: AlWindow::AugmentedExtended { size: 12, reserved: 0 },
                ..base
            }),
            expected("1", "011", "00", "11100000")
        );
    }

    #[test]
    fn al_setup_rejects_reserved_and_short_pdus() {
        // Set-up report 111 is reserved
        assert!(AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr("100010011000111110000011111")).is_err());
        // Augmented window size 0 is reserved
        assert!(AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr("100010011000111000000011001000000")).is_err());
        // Cut short
        assert!(AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr("1000100110001111100000110")).is_err());
        // Another PDU type
        assert!(AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr("111110011000111110000011001")).is_err());
    }
}
