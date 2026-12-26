/// Clause 21.2.3.4 AL-DISC, "Report" element
/// Bits: 3. Values 5 to 7 are reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AlDiscReport {
    Success = 0,
    Close = 1,
    Reject = 2,
    ServiceNotSupported = 3,
    ServiceTemporarilyUnavailable = 4,
}

impl std::convert::TryFrom<u64> for AlDiscReport {
    type Error = ();
    fn try_from(x: u64) -> Result<Self, Self::Error> {
        match x {
            0 => Ok(AlDiscReport::Success),
            1 => Ok(AlDiscReport::Close),
            2 => Ok(AlDiscReport::Reject),
            3 => Ok(AlDiscReport::ServiceNotSupported),
            4 => Ok(AlDiscReport::ServiceTemporarilyUnavailable),
            _ => Err(()),
        }
    }
}

impl AlDiscReport {
    /// Convert this enum back into the raw integer value
    pub fn into_raw(self) -> u64 {
        self as u64
    }
}

impl From<AlDiscReport> for u64 {
    fn from(e: AlDiscReport) -> Self {
        e.into_raw()
    }
}

impl core::fmt::Display for AlDiscReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}
