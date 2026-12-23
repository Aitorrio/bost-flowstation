use core::fmt;

use tetra_core::BitBuffer;
use tetra_core::pdu_parse_error::*;
use tetra_core::{expect_pdu_type, let_field};

use crate::llc::enums::llc_pdu_type::LlcPduType;

/// "Acknowledgement length" 000000: SDU correctly received
const ACK_LEN_SDU_RECEIVED: u64 = 0;
/// "Acknowledgement length" 111111: repeat the entire SDU
const ACK_LEN_REPEAT_SDU: u64 = 63;
/// S(R) 11111010: the rest of the SDU is correctly received. Only in the last of several blocks
/// for one TL-SDU, with an acknowledgement length of 1.
pub const SR_REST_RECEIVED: u8 = 250;

/// What an acknowledgement block says about its TL-SDU (table 21.13)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckStatus {
    /// The whole TL-SDU is correctly received
    SduReceived,
    /// The FCS check failed: the whole TL-SDU has to be sent again
    RepeatSdu,
    /// Selective acknowledgement
    Segments {
        /// S(R): the oldest segment not yet correctly received
        sr: u8,
        /// Status of the segments after S(R), one after the other; true is correctly received.
        /// At most `AckStatus::MAX_BITMAP_LEN` of them.
        bitmap: Vec<bool>,
    },
}

impl AckStatus {
    /// The acknowledgement length counts S(R) and the bit map, and ends at 62
    pub const MAX_BITMAP_LEN: usize = 61;
}

/// Acknowledgement block, table 21.13
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AckBlock {
    /// 3 bits, N(R): the TL-SDU this block is about
    pub nr: u8,
    pub status: AckStatus,
}

impl AckBlock {
    /// Bits on the air
    pub fn compute_len(&self) -> usize {
        match &self.status {
            AckStatus::SduReceived | AckStatus::RepeatSdu => 9,
            AckStatus::Segments { bitmap, .. } => 17 + bitmap.len(),
        }
    }

    fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, nr, 3);
        let_field!(buf, ack_length, 6);
        let status = match ack_length {
            ACK_LEN_SDU_RECEIVED => AckStatus::SduReceived,
            ACK_LEN_REPEAT_SDU => AckStatus::RepeatSdu,
            _ => {
                let_field!(buf, sr, 8);
                if sr > SR_REST_RECEIVED as u64 {
                    // Reserved values
                    return Err(PduParseErr::InvalidValue { field: "sr", value: sr });
                }
                let mut bitmap = Vec::with_capacity(ack_length as usize - 1);
                for _ in 1..ack_length {
                    let_field!(buf, status, 1);
                    bitmap.push(status == 1);
                }
                AckStatus::Segments { sr: sr as u8, bitmap }
            }
        };
        Ok(AckBlock { nr: nr as u8, status })
    }

    fn to_bitbuf(&self, buf: &mut BitBuffer) {
        buf.write_bits(self.nr as u64, 3);
        match &self.status {
            AckStatus::SduReceived => buf.write_bits(ACK_LEN_SDU_RECEIVED, 6),
            AckStatus::RepeatSdu => buf.write_bits(ACK_LEN_REPEAT_SDU, 6),
            AckStatus::Segments { sr, bitmap } => {
                assert!(bitmap.len() <= AckStatus::MAX_BITMAP_LEN, "acknowledgement bit map too long");
                buf.write_bits(bitmap.len() as u64 + 1, 6);
                buf.write_bits(*sr as u64, 8);
                for received in bitmap {
                    buf.write_bit(*received as u8);
                }
            }
        }
    }
}

/// Clause 21.2.3.1 AL-ACK (receiver ready) and AL-RNR (receiver not ready), original advanced link
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlAck {
    /// 1 bit, "Flow control": true is AL-ACK, false is AL-RNR
    pub receiver_ready: bool,
    /// At least one block, the oldest TL-SDU first
    pub blocks: Vec<AckBlock>,
}

impl AlAck {
    /// Bits on the air
    pub fn compute_len(&self) -> usize {
        5 + self.blocks.iter().map(AckBlock::compute_len).sum::<usize>()
    }

    pub fn from_bitbuf(buf: &mut BitBuffer) -> Result<Self, PduParseErr> {
        let_field!(buf, pdu_type, 4);
        expect_pdu_type!(pdu_type, LlcPduType::AlAckAlRnr)?;
        let_field!(buf, flow_control, 1);

        let mut blocks = vec![AckBlock::from_bitbuf(buf)?];
        while buf.get_len_remaining() > 0 {
            blocks.push(AckBlock::from_bitbuf(buf)?);
        }

        Ok(AlAck {
            receiver_ready: flow_control == 1,
            blocks,
        })
    }

    pub fn to_bitbuf(&self, buf: &mut BitBuffer) {
        assert!(!self.blocks.is_empty(), "the first acknowledgement block is mandatory");
        buf.write_bits(LlcPduType::AlAckAlRnr.into_raw(), 4);
        buf.write_bits(self.receiver_ready as u64, 1);
        for block in &self.blocks {
            block.to_bitbuf(buf);
        }
    }
}

impl fmt::Display for AlAck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {{", if self.receiver_ready { "al_ack" } else { "al_rnr" })?;
        for block in &self.blocks {
            match &block.status {
                AckStatus::SduReceived => write!(f, " nr: {} received", block.nr)?,
                AckStatus::RepeatSdu => write!(f, " nr: {} repeat", block.nr)?,
                AckStatus::Segments { sr, bitmap } => {
                    write!(f, " nr: {} sr: {} ", block.nr, sr)?;
                    for received in bitmap {
                        write!(f, "{}", *received as u8)?;
                    }
                }
            }
        }
        write!(f, " }}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(pdu: &AlAck) -> String {
        let mut buf = BitBuffer::new_autoexpand(32);
        pdu.to_bitbuf(&mut buf);
        assert_eq!(buf.get_len_written(), pdu.compute_len());
        buf.seek(0);
        assert_eq!(&AlAck::from_bitbuf(&mut buf).expect("AL-ACK should parse"), pdu);
        buf.to_bitstr()
    }

    #[test]
    fn whole_sdus_have_no_segment_elements() {
        let pdu = AlAck {
            receiver_ready: true,
            blocks: vec![
                AckBlock {
                    nr: 7,
                    status: AckStatus::SduReceived,
                },
                AckBlock {
                    nr: 0,
                    status: AckStatus::RepeatSdu,
                },
            ],
        };
        assert_eq!(round_trip(&pdu), ["1011", "1", "111", "000000", "000", "111111"].concat());
    }

    #[test]
    fn segments_are_counted_from_the_first_missing_one() {
        // Only S(R): "all segments up to 4 received, 5 not yet"
        let pdu = AlAck {
            receiver_ready: false,
            blocks: vec![AckBlock {
                nr: 2,
                status: AckStatus::Segments { sr: 5, bitmap: vec![] },
            }],
        };
        assert_eq!(round_trip(&pdu), ["1011", "0", "010", "000001", "00000101"].concat());

        // Segment 1 missing, 2 and 4 received, 3 missing
        let pdu = AlAck {
            receiver_ready: true,
            blocks: vec![AckBlock {
                nr: 1,
                status: AckStatus::Segments {
                    sr: 1,
                    bitmap: vec![true, false, true],
                },
            }],
        };
        assert_eq!(round_trip(&pdu), ["1011", "1", "001", "000100", "00000001", "101"].concat());
    }

    /// The example of clause 21.2.3.1: of 60 segments only 0 and 58 are missing. One block takes
    /// 76 bits, two blocks take 35.
    #[test]
    fn standard_example_of_one_and_two_blocks() {
        let mut bitmap = vec![true; 59];
        bitmap[57] = false;
        let one = AckBlock {
            nr: 0,
            status: AckStatus::Segments { sr: 0, bitmap },
        };
        assert_eq!(one.compute_len(), 76);
        round_trip(&AlAck {
            receiver_ready: true,
            blocks: vec![one],
        });

        let two = vec![
            AckBlock {
                nr: 0,
                status: AckStatus::Segments { sr: 0, bitmap: vec![] },
            },
            AckBlock {
                nr: 0,
                status: AckStatus::Segments {
                    sr: 58,
                    bitmap: vec![true],
                },
            },
        ];
        assert_eq!(two.iter().map(AckBlock::compute_len).sum::<usize>(), 35);
        round_trip(&AlAck {
            receiver_ready: true,
            blocks: two,
        });
    }

    #[test]
    fn longest_block() {
        let pdu = AlAck {
            receiver_ready: true,
            blocks: vec![AckBlock {
                nr: 3,
                status: AckStatus::Segments {
                    sr: 0,
                    bitmap: vec![true; AckStatus::MAX_BITMAP_LEN],
                },
            }],
        };
        let bits = round_trip(&pdu);
        assert_eq!(&bits[8..14], "111110", "62 acknowledged segments");
    }

    #[test]
    fn malformed_acknowledgements_are_rejected() {
        // No block
        assert!(AlAck::from_bitbuf(&mut BitBuffer::from_bitstr("10111")).is_err());
        // Bit map shorter than the acknowledgement length says
        assert!(AlAck::from_bitbuf(&mut BitBuffer::from_bitstr("101110010001000000000110")).is_err());
        // S(R) 251 is reserved
        assert!(AlAck::from_bitbuf(&mut BitBuffer::from_bitstr("1011100100000111111011")).is_err());
        // Bits after the last block
        assert!(AlAck::from_bitbuf(&mut BitBuffer::from_bitstr("1011100100000000")).is_err());
    }
}
