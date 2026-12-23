use core::fmt;

use tetra_core::BitBuffer;
use tetra_core::pdu_parse_error::*;
use tetra_core::{expect_pdu_type, let_field};

use crate::llc::enums::al_reconnect_report::AlReconnectReport;
use crate::llc::enums::llc_pdu_type::LlcPduType;

/// Clause 21.2.3.4a AL-RECONNECT
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlReconnect {
    /// 1 bit, acknowledged or unacknowledged service (reconnection exists for the acknowledged one)
    pub acknowledged: bool,
    /// 2 bits, N.261: 0 is advanced link number 1
    pub link_number: u8,
    /// 2 bits
    pub report: AlReconnectReport,
}

impl AlReconnect {
    pub fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, pdu_type, 4);
        expect_pdu_type!(pdu_type, LlcPduType::AlReconnect)?;
        let_field!(buf, service, 1);
        let_field!(buf, link_number, 2);
        let_field!(buf, reconnect_report, 2);
        let report = AlReconnectReport::try_from(reconnect_report).map_err(|_| PduParseErr::InvalidValue {
            field: "reconnect_report",
            value: reconnect_report,
        })?;

        Ok(AlReconnect {
            acknowledged: service == 1,
            link_number: link_number as u8,
            report,
        })
    }

    pub fn to_bitbuf(&self, buf: &mut BitBuffer) {
        buf.write_bits(LlcPduType::AlReconnect.into_raw(), 4);
        buf.write_bits(self.acknowledged as u64, 1);
        buf.write_bits(self.link_number as u64, 2);
        buf.write_bits(self.report.into_raw(), 2);
    }
}

impl fmt::Display for AlReconnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "al_reconnect {{ report: {}, acknowledged: {}, link: {} }}",
            self.report,
            self.acknowledged,
            self.link_number + 1
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn al_reconnect_layout() {
        for (report, bits) in [
            (AlReconnectReport::Propose, "00"),
            (AlReconnectReport::Reject, "01"),
            (AlReconnectReport::Accept, "10"),
        ] {
            let pdu = AlReconnect {
                acknowledged: true,
                link_number: 0,
                report,
            };
            let mut buf = BitBuffer::new_autoexpand(16);
            pdu.to_bitbuf(&mut buf);
            buf.seek(0);
            assert_eq!(buf.to_bitstr(), "1100100".to_owned() + bits);
            assert_eq!(AlReconnect::from_bitbuf(&mut buf).unwrap(), pdu);
        }
        // Report 11 is reserved
        assert!(AlReconnect::from_bitbuf(&mut BitBuffer::from_bitstr("110010011")).is_err());
    }
}
