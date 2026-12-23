/// Clause 21.2.3.4a AL-RECONNECT, "Reconnect report" element
/// Bits: 2. Value 3 is reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AlReconnectReport {
    Propose = 0,
    Reject = 1,
    Accept = 2,
}

impl std::convert::TryFrom<u64> for AlReconnectReport {
    type Error = ();
    fn try_from(x: u64) -> Result<Self, Self::Error> {
        match x {
            0 => Ok(AlReconnectReport::Propose),
            1 => Ok(AlReconnectReport::Reject),
            2 => Ok(AlReconnectReport::Accept),
            _ => Err(()),
        }
    }
}

impl AlReconnectReport {
    /// Convert this enum back into the raw integer value
    pub fn into_raw(self) -> u64 {
        self as u64
    }
}

impl From<AlReconnectReport> for u64 {
    fn from(e: AlReconnectReport) -> Self {
        e.into_raw()
    }
}

impl core::fmt::Display for AlReconnectReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}
