/// Clause 21.2.3.5 AL-SETUP, "Set-up report" element
/// Bits: 3. Values 5 to 7 are reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AlSetupReport {
    Success = 0,
    ServiceDefinition = 1,
    ServiceChange = 2,
    Reset = 3,
    /// "Success, but SNDCP QoS incomplete"
    SuccessQosIncomplete = 4,
}

impl std::convert::TryFrom<u64> for AlSetupReport {
    type Error = ();
    fn try_from(x: u64) -> Result<Self, Self::Error> {
        match x {
            0 => Ok(AlSetupReport::Success),
            1 => Ok(AlSetupReport::ServiceDefinition),
            2 => Ok(AlSetupReport::ServiceChange),
            3 => Ok(AlSetupReport::Reset),
            4 => Ok(AlSetupReport::SuccessQosIncomplete),
            _ => Err(()),
        }
    }
}

impl AlSetupReport {
    /// Convert this enum back into the raw integer value
    pub fn into_raw(self) -> u64 {
        self as u64
    }
}

impl From<AlSetupReport> for u64 {
    fn from(e: AlSetupReport) -> Self {
        e.into_raw()
    }
}

impl core::fmt::Display for AlSetupReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self)
    }
}
