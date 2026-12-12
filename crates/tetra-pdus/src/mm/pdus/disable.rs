//! Temporary disable and enable of a subscription ("stun" / "unstun"), ETSI TS 100 392-7 clause 5.4,
//! PDUs in annex A.6. Only the forms without an authentication challenge are built, and only
//! temporary disabling: there is deliberately no way to build a permanent (kill) command.

use tetra_core::{BitBuffer, expect_pdu_type, pdu_parse_error::PduParseErr};

use crate::mm::enums::{mm_pdu_type_dl::MmPduTypeDl, mm_pdu_type_ul::MmPduTypeUl};

/// D-DISABLE of one subscription, temporary (table A.31). `mni` is the address extension.
pub fn d_disable_subscription(buffer: &mut BitBuffer, mni: u32, ssi: u32) {
    buffer.write_bits(MmPduTypeDl::DDisable.into_raw(), 4);
    buffer.write_bits(0, 1); // intent
    buffer.write_bits(0, 1); // disabling type: temporary
    buffer.write_bits(0, 1); // equipment disable: no
    buffer.write_bits(1, 1); // subscription disable: yes
    buffer.write_bits(mni as u64, 24);
    buffer.write_bits(ssi as u64, 24);
    buffer.write_bits(0, 1); // o-bit: no challenge, no proprietary element
}

/// D-ENABLE of one subscription (table A.32).
pub fn d_enable_subscription(buffer: &mut BitBuffer, mni: u32, ssi: u32) {
    buffer.write_bits(MmPduTypeDl::DEnable.into_raw(), 4);
    buffer.write_bits(0, 1); // intent
    buffer.write_bits(0, 1); // equipment enable: no
    buffer.write_bits(1, 1); // subscription enable: yes
    buffer.write_bits(mni as u64, 24);
    buffer.write_bits(ssi as u64, 24);
    buffer.write_bits(0, 1); // o-bit
}

/// The fixed part of U-DISABLE STATUS (table A.33). The optional addresses after it are not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UDisableStatus {
    /// 0 enabled, 1 temporarily disabled, 2 permanently disabled
    pub equipment_status: u8,
    /// As `equipment_status`, for the subscription
    pub subscription_status: u8,
    /// Enable/disable result (table A.53), 0 = successful
    pub result: u8,
}

impl UDisableStatus {
    pub fn from_bitbuf(buffer: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let pdu_type = buffer.read_field(4, "pdu_type")?;
        expect_pdu_type!(pdu_type, MmPduTypeUl::UDisableStatus)?;
        Ok(Self {
            equipment_status: buffer.read_field(2, "equipment_status")? as u8,
            subscription_status: buffer.read_field(2, "subscription_status")? as u8,
            result: buffer.read_field(3, "enable_disable_result")? as u8,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(f: impl FnOnce(&mut BitBuffer)) -> String {
        let mut buf = BitBuffer::new_autoexpand(64);
        f(&mut buf);
        buf.to_bitstr()
    }

    #[test]
    fn disable_is_temporary_and_names_the_subscription() {
        let got = bits(|b| d_disable_subscription(b, 0x0c_c0_01, 2_320_001));
        assert_eq!(got, format!("0011{}{:024b}{:024b}0", "0001", 0x0c_c0_01, 2_320_001));
    }

    #[test]
    fn enable_names_the_subscription() {
        let got = bits(|b| d_enable_subscription(b, 0x0c_c0_01, 2_320_001));
        assert_eq!(got, format!("0100{}{:024b}{:024b}0", "001", 0x0c_c0_01, 2_320_001));
    }

    #[test]
    fn status_of_the_radio_is_read() {
        let mut buf = BitBuffer::from_bitstr("101100010000");
        let got = UDisableStatus::from_bitbuf(&mut buf).unwrap();
        assert_eq!(got, UDisableStatus { equipment_status: 0, subscription_status: 1, result: 0 });
    }
}
