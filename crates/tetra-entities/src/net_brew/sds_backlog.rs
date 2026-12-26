//! Text messages kept while the server is away.
//!
//! A radio that sends an SDS towards the network while the Brew link is down gets no failure:
//! the station used to drop the message. Text messages are now kept here and sent once the link
//! is back, with the time the station received them when the server offers
//! [`BREW_EXT_SDS_TIME`](super::protocol::BREW_EXT_SDS_TIME).
//!
//! Only text is kept (protocol identifier, TS 100 392-2 V3.10.1 clause 29.4.3.9, table 29.21):
//! simple text messaging (0x02), simple immediate text messaging (0x09), and from text
//! messaging (0x82) and immediate text messaging (0x89), which use SDS-TL, the SDS-TRANSFER
//! (message type 0000, clause 29.4.3.8, table 29.20). Positions, status and SDS-TL reports are
//! worth nothing minutes later and are not kept.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use tetra_config::bluestation::CfgBrew;
use tetra_saps::control::enums::sds_user_data::SdsUserData;
use tetra_saps::control::sds::CmceSdsData;

/// At most this many messages wait; the oldest goes when one more arrives.
pub const MAX_KEPT: usize = 200;
/// A message older than this is not sent any more.
pub const MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// A text message as the radio sent it (see the module text).
pub fn is_text(data: &SdsUserData) -> bool {
    let SdsUserData::Type4(_, bytes) = data else { return false };
    match bytes.first() {
        Some(0x02) | Some(0x09) => true,
        Some(0x82) | Some(0x89) => bytes.get(1).is_some_and(|b| b >> 4 == 0),
        _ => false,
    }
}

struct Kept {
    at: Instant,
    /// Unix time in milliseconds when the station received it.
    received_ms: u64,
    sds: CmceSdsData,
}

#[derive(Default)]
pub struct SdsBacklog {
    kept: VecDeque<Kept>,
}

impl SdsBacklog {
    /// Messages were accepted for a specific server and station login. A change to
    /// retry timers or a password refresh for the same login keeps the queue.
    pub(super) fn profile_changed(&mut self, old: &CfgBrew, new: &CfgBrew) {
        if !self.kept.is_empty()
            && (!new.feature_sds_enabled || old.host != new.host || old.port != new.port || old.tls != new.tls || old.username != new.username)
        {
            tracing::warn!("Brew: SDS destination changed or forwarding disabled, dropping {} queued text messages", self.kept.len());
            self.kept.clear();
        }
    }

    /// Keeps `sds`. False: it is not a text message and was not kept.
    pub fn keep(&mut self, sds: CmceSdsData, now: Instant, received_ms: u64) -> bool {
        if !is_text(&sds.user_defined_data) {
            return false;
        }
        if self.kept.len() >= MAX_KEPT {
            self.kept.pop_front();
        }
        self.kept.push_back(Kept { at: now, received_ms, sds });
        true
    }

    /// Everything kept, oldest first, with the time it was received; with it the number of
    /// messages that were too old and are dropped.
    pub fn take(&mut self, now: Instant) -> (Vec<(u64, CmceSdsData)>, usize) {
        let all = std::mem::take(&mut self.kept);
        let total = all.len();
        let fresh: Vec<_> = all.into_iter().filter(|k| now.duration_since(k.at) <= MAX_AGE).map(|k| (k.received_ms, k.sds)).collect();
        let expired = total - fresh.len();
        (fresh, expired)
    }

    pub fn len(&self) -> usize {
        self.kept.len()
    }

    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sds(bytes: &[u8]) -> CmceSdsData {
        CmceSdsData { source_issi: 2320972, dest_issi: 2320001, user_defined_data: SdsUserData::Type4((bytes.len() * 8) as u16, bytes.to_vec()) }
    }

    #[test]
    fn only_text_messages_are_kept() {
        assert!(is_text(&sds(&[0x82, 0x04, 0x01, 0x01, b'h', b'i']).user_defined_data), "SDS-TL text, SDS-TRANSFER");
        assert!(is_text(&sds(&[0x89, 0x00, 0x01, 0x01, b'h']).user_defined_data), "immediate text");
        assert!(is_text(&sds(&[0x02, 0x01, b'h', b'i']).user_defined_data), "simple text");
        assert!(is_text(&sds(&[0x09, 0x01, b'h']).user_defined_data), "simple immediate text");
        assert!(!is_text(&sds(&[0x82, 0x10, 0x00, 0x01]).user_defined_data), "SDS-REPORT");
        assert!(!is_text(&sds(&[0x82, 0x20, 0x00, 0x01]).user_defined_data), "SDS-ACK");
        assert!(!is_text(&sds(&[0x0A, 0x00, 0x00]).user_defined_data), "LIP");
        assert!(!is_text(&sds(&[0x83, 0x00]).user_defined_data), "location system");
        assert!(!is_text(&SdsUserData::Type1(0x8001)), "status");
        assert!(!is_text(&sds(&[]).user_defined_data));
    }

    #[test]
    fn queued_text_stays_with_its_server_and_login() {
        use tetra_config::bluestation::{CfgBrewDto, apply_brew_patch};
        let old = apply_brew_patch(CfgBrewDto {
            host: "first.example".into(),
            port: 443,
            tls: true,
            username: 1,
            feature_sds_enabled: true,
            ..Default::default()
        });
        for new in [
            CfgBrew { host: "second.example".into(), ..old.clone() },
            CfgBrew { port: 8443, ..old.clone() },
            CfgBrew { tls: false, ..old.clone() },
            CfgBrew { username: Some("2".into()), ..old.clone() },
            CfgBrew { feature_sds_enabled: false, ..old.clone() },
        ] {
            let mut queue = SdsBacklog::default();
            assert!(queue.keep(sds(&[0x02, 0x01, b'a']), Instant::now(), 1));
            queue.profile_changed(&old, &CfgBrew { reconnect_delay: Duration::from_secs(8), ..old.clone() });
            assert_eq!(queue.len(), 1);
            queue.profile_changed(&old, &new);
            assert!(queue.is_empty());
        }
    }

    #[test]
    fn keeps_the_newest_and_drops_what_is_too_old() {
        let t0 = Instant::now();
        let mut b = SdsBacklog::default();
        assert!(!b.keep(sds(&[0x0A, 0x00]), t0, 1));
        for n in 0..(MAX_KEPT as u64 + 5) {
            assert!(b.keep(sds(&[0x02, 0x01, n as u8]), t0 + Duration::from_secs(n), 1_000 + n));
        }
        assert_eq!(b.len(), MAX_KEPT);
        // The first 5 fell out; of the rest those older than MAX_AGE at the time of sending go.
        let now = t0 + Duration::from_secs(5 + 10) + MAX_AGE;
        let (fresh, expired) = b.take(now);
        assert_eq!(expired, 10);
        assert_eq!(fresh.len(), MAX_KEPT - 10);
        assert_eq!(fresh[0].0, 1_015, "oldest first, with its own time");
        assert!(b.is_empty());
    }
}
