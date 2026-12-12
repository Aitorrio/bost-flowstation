#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdsUserData {
    /// Type field 0, 16 bits, short_data_type_identifier == 0
    Type1(u16),
    /// Type field 1, 32 bits, short_data_type_identifier == 1
    Type2(u32),
    /// Type field 2, 64 bits, short_data_type_identifier == 2
    Type3(u64),
    /// Type field 3, variable length, short_data_type_identifier == 3
    Type4(u16, Vec<u8>),
    /// A pre-coded status (U-STATUS / D-STATUS, ETSI TS 100 392-2 clause 14.8.34), carried between
    /// the entities like an SDS. It is not a short data type of D-SDS-DATA: it goes on the air as
    /// D-STATUS, and over Brew as a 16 bit SDS marked as a status (extension `status-msg`).
    /// The flag says the cell that received it has answered the sender already (TTR 001-01
    /// clause 11.3), so nobody further on does it again.
    Status(u16, bool),
}

impl SdsUserData {
    pub fn type_identifier(&self) -> u8 {
        match self {
            SdsUserData::Type1(_) | SdsUserData::Status(..) => 0,
            SdsUserData::Type2(_) => 1,
            SdsUserData::Type3(_) => 2,
            SdsUserData::Type4(_, _) => 3,
        }
    }

    pub fn length_bits(&self) -> u16 {
        match self {
            SdsUserData::Type1(_) | SdsUserData::Status(..) => 16,
            SdsUserData::Type2(_) => 32,
            SdsUserData::Type3(_) => 64,
            SdsUserData::Type4(len_bits, _) => *len_bits,
        }
    }

    pub fn to_arr(&self) -> Vec<u8> {
        match self {
            SdsUserData::Type1(value) | SdsUserData::Status(value, _) => value.to_be_bytes().to_vec(),
            SdsUserData::Type2(value) => value.to_be_bytes().to_vec(),
            SdsUserData::Type3(value) => value.to_be_bytes().to_vec(),
            SdsUserData::Type4(_, data) => data.clone(),
        }
    }
}
