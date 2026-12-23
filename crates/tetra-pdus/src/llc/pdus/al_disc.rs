use core::fmt;

use tetra_core::BitBuffer;
use tetra_core::pdu_parse_error::*;
use tetra_core::{expect_pdu_type, let_field};

use crate::llc::enums::al_disc_report::AlDiscReport;
use crate::llc::enums::llc_pdu_type::LlcPduType;

/// Clause 21.2.3.4 AL-DISC
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlDisc {
    /// 1 bit, acknowledged or unacknowledged service
    pub acknowledged: bool,
    /// 2 bits, N.261: 0 is advanced link number 1
    pub link_number: u8,
    /// 3 bits
    pub report: AlDiscReport,
}

impl AlDisc {
    pub fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, pdu_type, 4);
        expect_pdu_type!(pdu_type, LlcPduType::AlDisc)?;
        let_field!(buf, service, 1);
        let_field!(buf, link_number, 2);
        let_field!(buf, report, 3);
        let report = AlDiscReport::try_from(report).map_err(|_| PduParseErr::InvalidValue {
            field: "report",
            value: report,
        })?;

        Ok(AlDisc {
            acknowledged: service == 1,
            link_number: link_number as u8,
            report,
        })
    }

    pub fn to_bitbuf(&self, buf: &mut BitBuffer) {
        buf.write_bits(LlcPduType::AlDisc.into_raw(), 4);
        buf.write_bits(self.acknowledged as u64, 1);
        buf.write_bits(self.link_number as u64, 2);
        buf.write_bits(self.report.into_raw(), 3);
    }
}

impl fmt::Display for AlDisc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "al_disc {{ report: {}, acknowledged: {}, link: {} }}",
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
    fn al_disc_layout() {
        for (report, bits) in [
            (AlDiscReport::Success, "000"),
            (AlDiscReport::Close, "001"),
            (AlDiscReport::Reject, "010"),
            (AlDiscReport::ServiceNotSupported, "011"),
            (AlDiscReport::ServiceTemporarilyUnavailable, "100"),
        ] {
            let pdu = AlDisc {
                acknowledged: true,
                link_number: 2,
                report,
            };
            let mut buf = BitBuffer::new_autoexpand(16);
            pdu.to_bitbuf(&mut buf);
            buf.seek(0);
            assert_eq!(buf.to_bitstr(), "1111110".to_owned() + bits);
            assert_eq!(AlDisc::from_bitbuf(&mut buf).unwrap(), pdu);
        }
        // Report 101 is reserved
        assert!(AlDisc::from_bitbuf(&mut BitBuffer::from_bitstr("1111100101")).is_err());
    }
}
