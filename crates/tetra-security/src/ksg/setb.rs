//! TEA set B: TEA5, TEA6 and TEA7 (ETSI TS 104 053-2 V1.1.1).
//!
//! The three generators share one construction and differ only in their combining function f
//! and in the four-byte algorithm name mixed into every counter block:
//!
//! ```text
//!   IVX  = 192-bit mixed IV from the 80-bit IV: a 10-stage recursion over GF(2^8)
//!          b[i] = b[i−10] ⊕ b[i−9] ⊕ 0xD7·b[i−1]  (i = 10 … 43), IVX = b[20 … 43]   (clause 5.2)
//!   CKM, IVM = for i in 0 … 47: f(CK nibble i ‖ IVX nibble i) → CKM nibble i ‖ IVM nibble i
//!                                                                                  (clause 5.3)
//!   KSS  = Rijndael-256/192(CKM) in counter mode over IVM ‖ "TEA5" ‖ j, j = 0, 1, … (clause 5.4)
//! ```
//!
//! Inputs are the 192-bit Extended Cipher Key (CKX), used directly (TS 100 392-7 V4.1.1
//! clause 6.3.2.4), and the 80-bit IV of clause 6.3.2.3, which beyond the frame numbering also
//! carries the direction, the uplink subslot, the carrier number, the location area, the colour
//! code and a PDU counter. The combining tables are transcribed mechanically from the
//! specification text in `setb_tables.rs`; the GF(2^8) multiplication table of clauses 5.5/6.5/7.5
//! is computed and checked against the specification's values in the tests.
//!
//! No public key stream vectors exist for set B; the tests pin the specification's worked table
//! lookups, the field arithmetic and the structural properties.

use super::{Ksg, rijndael256::Rijndael256};

include!("setb_tables.rs");

/// The 80-bit Initial Value of TEA set B (TS 100 392-7 V4.1.1 clause 6.3.2.3), stored as the
/// ten bytes b[0] … b[9] the generator consumes: IV(8i) is the most significant bit of b[i].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IvB(pub [u8; 10]);

impl IvB {
    /// Build the IV from its fields. `timeslot` 1–4, `frame` 1–18, `multiframe` 1–60,
    /// `hyperframe` 0–65535, `uplink`, `second_subslot` (uplink half slots only; false on the
    /// downlink), `carrier` the 12-bit carrier number, `la` the 14-bit location area, `cc` the
    /// 6-bit colour code, `pdu_counter` the per-slot PDU counter (0 unless PDU association).
    #[allow(clippy::too_many_arguments)]
    pub fn from_fields(
        timeslot: u8,
        frame: u8,
        multiframe: u8,
        hyperframe: u16,
        uplink: bool,
        second_subslot: bool,
        carrier: u16,
        la: u16,
        cc: u8,
        pdu_counter: u8,
    ) -> IvB {
        debug_assert!((1..=4).contains(&timeslot) && (1..=18).contains(&frame) && (1..=60).contains(&multiframe));
        // Field (value, width) in IV bit order, least significant bit first within each field.
        let fields: [(u32, u32); 10] = [
            (u32::from(timeslot - 1), 2),
            (u32::from(frame), 5),
            (u32::from(multiframe), 6),
            (u32::from(hyperframe), 16),
            (u32::from(uplink), 1),
            (u32::from(second_subslot), 1),
            (u32::from(carrier & 0x0FFF), 12),
            (u32::from(la & 0x3FFF), 14),
            (u32::from(cc & 0x3F), 6),
            (u32::from(pdu_counter), 8),
        ];
        let mut bits = [0u8; 10];
        let mut n = 0usize;
        for (value, width) in fields {
            for k in 0..width {
                if (value >> k) & 1 == 1 {
                    bits[n / 8] |= 0x80 >> (n % 8);
                }
                n += 1;
            }
        }
        debug_assert_eq!(n, 71);
        IvB(bits)
    }

    /// IV bit `n` (0 … 79) as the specification numbers it.
    pub fn bit(self, n: usize) -> u8 {
        (self.0[n / 8] >> (7 - n % 8)) & 1
    }
}

/// GF(2^8) multiplication by z^7 + z^6 + z^4 + z^2 + z + 1 (0xD7) modulo the Rijndael polynomial
/// x^8 + x^4 + x^3 + x + 1 — the lookup table of clauses 5.5, 6.5 and 7.5.
fn mul_d7(a: u8) -> u8 {
    let mut a = a;
    let mut b = 0xD7u8;
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 == 1 {
            p ^= a;
        }
        let carry = a & 0x80 != 0;
        a <<= 1;
        if carry {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

/// IV expansion (clause 5.2): the 80-bit IV becomes the 192-bit mixed IV, IVX.
fn expand_iv(iv: IvB) -> [u8; 24] {
    let mut b = [0u8; 44];
    b[..10].copy_from_slice(&iv.0);
    for i in 10..44 {
        b[i] = b[i - 10] ^ b[i - 9] ^ mul_d7(b[i - 1]);
    }
    let mut ivx = [0u8; 24];
    ivx.copy_from_slice(&b[20..44]);
    ivx
}

/// Nibble `i` (0 … 47) of a 192-bit value, bit-numbered from the most significant bit.
#[inline]
fn nibble(v: &[u8; 24], i: usize) -> u8 {
    if i % 2 == 0 { v[i / 2] >> 4 } else { v[i / 2] & 0x0F }
}

/// Mode key and mode IV derivation (clause 5.3) with the algorithm's combining function.
fn derive_mode(f: &[u8; 256], ck: &[u8; 24], ivx: &[u8; 24]) -> ([u8; 24], [u8; 24]) {
    let mut ckm = [0u8; 24];
    let mut ivm = [0u8; 24];
    for i in 0..48 {
        let out = f[usize::from(nibble(ck, i) << 4 | nibble(ivx, i))];
        let (hi, lo) = (out >> 4, out & 0x0F);
        if i % 2 == 0 {
            ckm[i / 2] |= hi << 4;
            ivm[i / 2] |= lo << 4;
        } else {
            ckm[i / 2] |= hi;
            ivm[i / 2] |= lo;
        }
    }
    (ckm, ivm)
}

/// A loaded set B generator: Rijndael-256/192 under the mode key, in counter mode over the mode
/// IV, the algorithm name and a 32-bit block counter (clause 5.4).
pub struct SetB {
    cipher: Rijndael256,
    ivm: [u8; 24],
    tag: [u8; 4],
    block: [u8; 32],
    used: usize,
    counter: u32,
}

impl SetB {
    fn new(f: &[u8; 256], tag: [u8; 4], ckx: &[u8; 24], iv: IvB) -> SetB {
        let ivx = expand_iv(iv);
        let (ckm, ivm) = derive_mode(f, ckx, &ivx);
        SetB { cipher: Rijndael256::new(&ckm), ivm, tag, block: [0; 32], used: 32, counter: 0 }
    }

    fn next_block(&mut self) {
        self.block[..24].copy_from_slice(&self.ivm);
        self.block[24..28].copy_from_slice(&self.tag);
        self.block[28..].copy_from_slice(&self.counter.to_be_bytes());
        self.cipher.encrypt_block(&mut self.block);
        self.counter = self.counter.wrapping_add(1);
        self.used = 0;
    }
}

impl Ksg for SetB {
    fn next_byte(&mut self) -> u8 {
        if self.used == 32 {
            self.next_block();
        }
        let b = self.block[self.used];
        self.used += 1;
        b
    }
}

macro_rules! set_b_algorithm {
    ($name:ident, $table:ident, $tag:literal, $doc:literal) => {
        #[doc = $doc]
        pub struct $name(SetB);

        impl $name {
            /// Load the 192-bit cipher key and the 80-bit IV.
            pub fn new(ckx: &[u8; 24], iv: IvB) -> $name {
                $name(SetB::new(&$table, *$tag, ckx, iv))
            }
        }

        impl Ksg for $name {
            fn next_byte(&mut self) -> u8 {
                self.0.next_byte()
            }
        }
    };
}

set_b_algorithm!(Tea5, F_TEA5, b"TEA5", "TEA5 (TS 104 053-2 clause 5): the commercial algorithm of set B.");
set_b_algorithm!(Tea6, F_TEA6, b"TEA6", "TEA6 (TS 104 053-2 clause 6): the European public-safety algorithm of set B.");
set_b_algorithm!(Tea7, F_TEA7, b"TEA7", "TEA7 (TS 104 053-2 clause 7): the export public-safety algorithm of set B.");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplication_table_matches_the_specification() {
        // Clause 5.5: "the value corresponding to 0x12 … is the byte value 0x6a", and the first
        // row of Table 1.
        assert_eq!(mul_d7(0x12), 0x6a);
        let row0 = [0x00, 0xd7, 0xb5, 0x62, 0x71, 0xa6, 0xc4, 0x13, 0xe2, 0x35, 0x57, 0x80, 0x93, 0x44, 0x26, 0xf1];
        for (x, want) in row0.iter().enumerate() {
            assert_eq!(mul_d7(x as u8), *want, "0x0{x:x}");
        }
        assert_eq!(mul_d7(0xff), 0x78, "last entry of Table 1");
        // Multiplication by a non-zero element is a bijection.
        let mut seen = [false; 256];
        for x in 0..=255u8 {
            let y = mul_d7(x);
            assert!(!seen[y as usize]);
            seen[y as usize] = true;
        }
    }

    #[test]
    fn combining_tables_match_the_worked_examples() {
        // Clauses 5.6, 6.6 and 7.6: f(0x12) = 0xcc, 0x20 and 0xcf respectively.
        assert_eq!(F_TEA5[0x12], 0xcc);
        assert_eq!(F_TEA6[0x12], 0x20);
        assert_eq!(F_TEA7[0x12], 0xcf);
        // TEA5 and TEA7 tables are permutations; the published TEA6 table is not (0xc6 and 0xce
        // appear twice, 0xcc and 0xe6 never — checked against the page image of the PDF).
        for (t, perm) in [(&F_TEA5, true), (&F_TEA6, false), (&F_TEA7, true)] {
            let mut seen = [0u8; 256];
            for &v in t.iter() {
                seen[v as usize] += 1;
            }
            assert_eq!(seen.iter().all(|&n| n == 1), perm);
        }
    }

    #[test]
    fn iv_fields_land_on_the_specified_bits() {
        // Clause 6.3.2.3 of TS 100 392-7: IV(0..1) slot−1 lsb first, IV(2..6) frame,
        // IV(7..12) multiframe, IV(13..28) hyperframe, IV(29) direction, IV(30) subslot,
        // IV(31..42) carrier, IV(43..56) LA, IV(57..62) colour code, IV(63..70) PDU counter.
        let iv = IvB::from_fields(4, 18, 60, 0x8001, true, true, 0x801, 0x2001, 0x21, 0x81);
        let field = |lo: usize, w: usize| -> u32 { (0..w).map(|k| u32::from(iv.bit(lo + k)) << k).sum() };
        assert_eq!(field(0, 2), 3);
        assert_eq!(field(2, 5), 18);
        assert_eq!(field(7, 6), 60);
        assert_eq!(field(13, 16), 0x8001);
        assert_eq!(field(29, 1), 1);
        assert_eq!(field(30, 1), 1);
        assert_eq!(field(31, 12), 0x801);
        assert_eq!(field(43, 14), 0x2001);
        assert_eq!(field(57, 6), 0x21);
        assert_eq!(field(63, 8), 0x81);
        assert_eq!(field(71, 9), 0, "IV(71..79) reserved zero");
        // Raw-byte cross-check. Packed most-significant-bit first, timeslot-1 = 0 (IV bits 0..1),
        // frame = 1 (IV bit 2 = 0x20) and multiframe = 1 (IV bit 7 = 0x01) all fall in the first
        // byte, so it reads 0x21 and the second byte stays 0.
        let iv2 = IvB::from_fields(1, 1, 1, 0, false, false, 0, 0, 0, 0);
        assert_eq!(iv2.0[0], 0x21);
        assert_eq!(iv2.0[1], 0x00);
    }

    #[test]
    fn iv_expansion_uses_the_recursion() {
        // With b[0] = 1 and the rest zero: b[10] = b[0] = 1, b[11] = b[1] ⊕ b[2] ⊕ D7·b[10] = 0xd7, …
        let ivx = expand_iv(IvB([0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        let mut b = [0u8; 44];
        b[0] = 1;
        for i in 10..44 {
            b[i] = b[i - 10] ^ b[i - 9] ^ mul_d7(b[i - 1]);
        }
        assert_eq!(b[10], 1);
        assert_eq!(b[11], 0xd7);
        assert_eq!(&ivx[..], &b[20..44]);
        assert!(ivx.iter().any(|&x| x != 0));
        assert_ne!(expand_iv(IvB([0; 10])), ivx);
        assert_eq!(expand_iv(IvB([0; 10])), [0; 24], "all-zero IV expands to zero");
    }

    #[test]
    fn mode_derivation_splits_f_into_key_and_iv_nibbles() {
        let ck = [0x12u8; 24]; // every nibble pair: 1 then 2
        let ivx = [0x34u8; 24]; // every nibble pair: 3 then 4
        let (ckm, ivm) = derive_mode(&F_TEA5, &ck, &ivx);
        // Even nibbles: f(0x13); odd nibbles: f(0x24).
        let (a, b) = (F_TEA5[0x13], F_TEA5[0x24]);
        assert_eq!(ckm[0], (a & 0xF0) | (b >> 4));
        assert_eq!(ivm[0], (a << 4) | (b & 0x0F));
        assert!(ckm.iter().all(|&x| x == ckm[0]) && ivm.iter().all(|&x| x == ivm[0]));
    }

    #[test]
    fn key_stream_is_deterministic_and_depends_on_everything() {
        let ck = [0xA7u8; 24];
        let iv = IvB::from_fields(2, 3, 4, 5, false, false, 921, 2, 1, 0);
        let mut a = [0u8; 48];
        let mut b = [0u8; 48];
        Tea5::new(&ck, iv).fill(&mut a);
        Tea5::new(&ck, iv).fill(&mut b);
        assert_eq!(a, b);
        assert!(a.iter().any(|&x| x != 0));
        assert_ne!(&a[..32], &a[32..48][..], "second counter block differs from the first");
        Tea5::new(&ck, IvB::from_fields(2, 3, 4, 5, true, false, 921, 2, 1, 0)).fill(&mut b);
        assert_ne!(a, b, "direction bit changes the stream");
        Tea5::new(&ck, IvB::from_fields(2, 3, 4, 5, false, false, 921, 2, 1, 1)).fill(&mut b);
        assert_ne!(a, b, "PDU counter changes the stream");
        let mut ck2 = ck;
        ck2[23] ^= 1;
        Tea5::new(&ck2, iv).fill(&mut b);
        assert_ne!(a, b, "key changes the stream");
        let mut c6 = [0u8; 48];
        let mut c7 = [0u8; 48];
        Tea6::new(&ck, iv).fill(&mut c6);
        Tea7::new(&ck, iv).fill(&mut c7);
        assert_ne!(a, c6);
        assert_ne!(a, c7);
        assert_ne!(c6, c7);
    }
}
