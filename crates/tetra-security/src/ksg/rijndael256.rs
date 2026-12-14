//! Rijndael with a 192-bit key and a selectable block size (Daemen & Rijmen, "AES proposal:
//! Rijndael", version 2, 1999). The TEA set B generators (ETSI TS 104 053-2) use the 256-bit
//! block variant, [`Rijndael256`]; the 128-bit block variant is AES-192 and is kept only to pin
//! the shared code to the FIPS-197 known answer.
//!
//! The round structure is that of AES. What changes with the block width Nb is the ShiftRows
//! offsets (1, 2, 3 for Nb = 4; 1, 3, 4 for Nb = 8 — Rijndael proposal table 1), the number of
//! rounds Nr = max(Nk, Nb) + 6 (12 for AES-192, 14 for the 256-bit block) and the length of the
//! key schedule. The S-box and the round constants are those of AES.
//!
//! No external crates and no `unsafe`, like the rest of this crate.

/// AES/Rijndael S-box (FIPS-197 Figure 7).
#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

/// Round constants, enough for the 120-word schedule of Nb = 8, Nk = 6 (20 applications).
#[rustfmt::skip]
const RCON: [u8; 21] = [
    0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36,
    0x6c, 0xd8, 0xab, 0x4d, 0x9a, 0x2f, 0x5e, 0xbc, 0x63, 0xc6,
];

/// Key size in bytes (Nk = 6 words).
pub const KEY: usize = 24;
const NK: usize = 6;

#[inline]
fn xtime(b: u8) -> u8 {
    (b << 1) ^ if b & 0x80 != 0 { 0x1b } else { 0 }
}

/// Rijndael with a 192-bit key and `NB` 32-bit columns of state (NB = 4: AES-192, NB = 8: the
/// 256-bit block used by TEA set B). `NR` must be max(NK, NB) + 6 and `WORDS` = NB × (NR + 1);
/// the two public aliases below fix them.
pub struct Rijndael<const NB: usize, const NR: usize, const WORDS: usize> {
    w: [[u8; 4]; WORDS],
}

/// The 256-bit block variant of the set B generators.
pub type Rijndael256 = Rijndael<8, 14, 120>;
/// AES-192, for the FIPS-197 known answer only.
#[cfg(test)]
pub type Aes192 = Rijndael<4, 12, 52>;

impl<const NB: usize, const NR: usize, const WORDS: usize> Rijndael<NB, NR, WORDS> {
    /// Build the key schedule for a 24-byte key.
    pub fn new(key: &[u8; KEY]) -> Self {
        debug_assert_eq!(NR, NB.max(NK) + 6);
        debug_assert_eq!(WORDS, NB * (NR + 1));
        let mut w = [[0u8; 4]; WORDS];
        for (i, word) in w.iter_mut().enumerate().take(NK) {
            *word = [key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]];
        }
        for i in NK..WORDS {
            let mut temp = w[i - 1];
            if i % NK == 0 {
                temp = [temp[1], temp[2], temp[3], temp[0]];
                for b in &mut temp {
                    *b = SBOX[*b as usize];
                }
                temp[0] ^= RCON[i / NK];
            }
            // Nk = 6: no extra SubWord step (that exists only for Nk > 6).
            let prev = w[i - NK];
            w[i] = [prev[0] ^ temp[0], prev[1] ^ temp[1], prev[2] ^ temp[2], prev[3] ^ temp[3]];
        }
        Rijndael { w }
    }

    /// Encrypt one block of 4 × NB bytes in place. The state is column-major: byte `r + 4c` is
    /// row r, column c, exactly as the bytes arrive.
    pub fn encrypt_block(&self, block: &mut [u8]) {
        debug_assert_eq!(block.len(), 4 * NB);
        self.add_round_key(block, 0);
        for round in 1..NR {
            sub_bytes(block);
            self.shift_rows(block);
            mix_columns(block);
            self.add_round_key(block, round);
        }
        sub_bytes(block);
        self.shift_rows(block);
        self.add_round_key(block, NR);
    }

    fn add_round_key(&self, state: &mut [u8], round: usize) {
        for c in 0..NB {
            let k = self.w[NB * round + c];
            for r in 0..4 {
                state[4 * c + r] ^= k[r];
            }
        }
    }

    /// ShiftRows: rows 1, 2, 3 rotate left by the offsets of Rijndael proposal table 1 —
    /// (1, 2, 3) for Nb = 4 and 6, (1, 3, 4) for Nb = 8.
    fn shift_rows(&self, state: &mut [u8]) {
        let shift: [usize; 4] = if NB == 8 { [0, 1, 3, 4] } else { [0, 1, 2, 3] };
        let mut s = [0u8; 32];
        s[..4 * NB].copy_from_slice(state);
        for r in 1..4 {
            for c in 0..NB {
                state[r + 4 * c] = s[r + 4 * ((c + shift[r]) % NB)];
            }
        }
    }
}

fn sub_bytes(state: &mut [u8]) {
    for b in state.iter_mut() {
        *b = SBOX[*b as usize];
    }
}

fn mix_columns(state: &mut [u8]) {
    for col in state.chunks_exact_mut(4) {
        let a = [col[0], col[1], col[2], col[3]];
        let x = [xtime(a[0]), xtime(a[1]), xtime(a[2]), xtime(a[3])];
        col[0] = x[0] ^ (x[1] ^ a[1]) ^ a[2] ^ a[3];
        col[1] = a[0] ^ x[1] ^ (x[2] ^ a[2]) ^ a[3];
        col[2] = a[0] ^ a[1] ^ x[2] ^ (x[3] ^ a[3]);
        col[3] = (x[0] ^ a[0]) ^ a[1] ^ a[2] ^ x[3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn round_constants_follow_xtime() {
        for i in 2..RCON.len() {
            assert_eq!(RCON[i], xtime(RCON[i - 1]));
        }
        assert_eq!(120 / NK, 20, "Nb = 8 schedule applies Rcon[1 ..= 20]");
    }

    #[test]
    fn aes192_fips197_c2() {
        // FIPS-197 Appendix C.2: the shared key schedule (Nk = 6), S-box, MixColumns and round
        // structure, with the Nb = 4 ShiftRows offsets.
        let mut key = [0u8; KEY];
        key.copy_from_slice(&hex("000102030405060708090a0b0c0d0e0f1011121314151617"));
        let mut block = hex("00112233445566778899aabbccddeeff");
        Aes192::new(&key).encrypt_block(&mut block);
        assert_eq!(block, hex("dda97ca4864cdfe06eaf70a0ec0d7191"));
    }

    #[test]
    fn rijndael256_is_a_key_and_block_dependent_bijection() {
        let a = Rijndael256::new(&[0x11; KEY]);
        let b = Rijndael256::new(&[0x12; KEY]);
        let x = [0u8; 32];
        let mut y = [0u8; 32];
        y[31] = 1;
        let (mut xa, mut ya, mut xb) = (x, y, x);
        a.encrypt_block(&mut xa);
        a.encrypt_block(&mut ya);
        b.encrypt_block(&mut xb);
        assert_ne!(xa, ya, "different blocks give different ciphertexts");
        assert_ne!(xa, xb, "different keys give different ciphertexts");
        assert_ne!(xa, x);
        // Every output byte position moves for a one-bit input change over a few trials
        // (diffusion through 14 rounds), a cheap guard against a mis-wired ShiftRows.
        let mut moved = [false; 32];
        for bit in 0..32 {
            let mut z = x;
            z[bit] ^= 1;
            a.encrypt_block(&mut z);
            for i in 0..32 {
                moved[i] |= z[i] != xa[i];
            }
        }
        assert!(moved.iter().all(|&m| m));
    }
}
