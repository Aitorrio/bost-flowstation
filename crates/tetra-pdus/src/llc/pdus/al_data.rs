use core::fmt;

use tetra_core::BitBuffer;
use tetra_core::pdu_parse_error::*;
use tetra_core::{expect_pdu_type, let_field};

use crate::llc::enums::llc_pdu_type::LlcPduType;

/// Header of the four data PDUs of the original advanced link; the segment of the TL-SDU follows.
/// - Clause 21.2.3.3 AL-DATA and AL-DATA-AR: any segment but the last
/// - Clause 21.2.3.2 AL-FINAL and AL-FINAL-AR: the last segment. The FCS ends the TL-SDU, so this
///   PDU carries at least a part of it, and the rest may be in the AL-DATA before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlData {
    /// 1 bit, FINAL: last segment of the TL-SDU
    pub is_final: bool,
    /// 1 bit, AR: the receiver has to acknowledge now
    pub ack_requested: bool,
    /// 3 bits, N(S): TL-SDU number
    pub ns: u8,
    /// 8 bits, S(S): segment number in the TL-SDU
    pub ss: u8,
}

impl AlData {
    /// Bits before the segment
    pub const HEADER_LEN: usize = 17;

    pub fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, pdu_type, 4);
        expect_pdu_type!(pdu_type, LlcPduType::AlDataAlFinal)?;
        let_field!(buf, is_final, 1);
        let_field!(buf, ack_requested, 1);
        let_field!(buf, ns, 3);
        let_field!(buf, ss, 8);

        Ok(AlData {
            is_final: is_final == 1,
            ack_requested: ack_requested == 1,
            ns: ns as u8,
            ss: ss as u8,
        })
    }

    pub fn to_bitbuf(&self, buf: &mut BitBuffer) {
        buf.write_bits(LlcPduType::AlDataAlFinal.into_raw(), 4);
        buf.write_bits(self.is_final as u64, 1);
        buf.write_bits(self.ack_requested as u64, 1);
        buf.write_bits(self.ns as u64, 3);
        buf.write_bits(self.ss as u64, 8);
    }
}

impl fmt::Display for AlData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{} {{ ns: {}, ss: {} }}",
            if self.is_final { "al_final" } else { "al_data" },
            if self.ack_requested { "_ar" } else { "" },
            self.ns,
            self.ss
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn al_data_header_layout() {
        for (is_final, ack_requested, bits) in [
            (false, false, "10010010110000111"),
            (false, true, "10010110110000111"),
            (true, false, "10011010110000111"),
            (true, true, "10011110110000111"),
        ] {
            let pdu = AlData {
                is_final,
                ack_requested,
                ns: 5,
                ss: 0x87,
            };
            let mut buf = BitBuffer::new_autoexpand(32);
            pdu.to_bitbuf(&mut buf);
            assert_eq!(buf.get_len_written(), AlData::HEADER_LEN);
            // The segment follows the header and is left for the caller
            buf.write_bits(0b1010, 4);
            buf.seek(0);
            assert_eq!(buf.to_bitstr(), bits.to_owned() + "1010");
            assert_eq!(AlData::from_bitbuf(&mut buf).unwrap(), pdu);
            assert_eq!(buf.get_len_remaining(), 4);
        }
    }

    #[test]
    fn al_data_rejects_other_and_short_pdus() {
        assert!(AlData::from_bitbuf(&mut BitBuffer::from_bitstr("10110010110000111")).is_err());
        assert!(AlData::from_bitbuf(&mut BitBuffer::from_bitstr("1001001011000011")).is_err());
    }
}
