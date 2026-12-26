//! Packet data state of the MSs on a cell as the SwMI keeps it (TS 100 392-2 clause 28.2.4.7 and
//! table 28.13). Holds the rules and no I/O: [`super::sndcp_bs::Sndcp`] reports what happens and sends
//! the SN-END OF DATA PDUs that [`Sessions::tick`] asks for.

use std::collections::{BTreeMap, BTreeSet};

use tetra_core::{TdmaTime, TetraAddress, TxReporter, TxState, multiframes};

/// READY timer of the station, about 8 seconds. Shorter than the 10 s given to the MS with its PDP
/// context, so that the station takes the MS off the packet data channel and the MS only has to do so
/// itself when it no longer hears the station (clause 28.2.6.2 note 1).
const READY_TIMER: u32 = multiframes!(8);
/// STANDBY timer, 10 minutes like the MS has it from its PDP context
const STANDBY_TIMER: u32 = multiframes!(589);

enum State {
    Standby {
        /// Start of the STANDBY timer
        since: TdmaTime,
    },
    Ready {
        /// Start of the READY timer
        since: TdmaTime,
        /// The SN-DATA TRANSMIT RESPONSE that sends the MS to the channel, until it has been transmitted
        accept: Option<TxReporter>,
        /// The MS has sent SN-END OF DATA and waits for ours
        end_requested: bool,
    },
}

struct Session {
    addr: TetraAddress,
    /// PDP contexts: IPv4 address by NSAPI
    contexts: BTreeMap<u8, [u8; 4]>,
    registered: bool,
    state: State,
    /// SN-DATA PDUs on their way to the MS
    sending: Vec<TxReporter>,
}

/// An MS as the dashboard shows it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    pub ready: bool,
    pub addresses: Vec<[u8; 4]>,
}

/// The MSs in STANDBY or READY state. One that is not listed is in IDLE state.
#[derive(Default)]
pub struct Sessions {
    by_issi: BTreeMap<u32, Session>,
    changed: BTreeSet<u32>,
}

impl Sessions {
    fn entry(&mut self, now: TdmaTime, addr: TetraAddress) -> &mut Session {
        self.by_issi.entry(addr.ssi).or_insert_with(|| Session {
            addr,
            contexts: BTreeMap::new(),
            registered: false,
            state: State::Standby { since: now },
            sending: Vec::new(),
        })
    }

    /// PDP context activation
    pub fn activate(&mut self, now: TdmaTime, addr: TetraAddress, nsapi: u8, ipv4: [u8; 4]) {
        self.changed.insert(addr.ssi);
        let session = self.entry(now, addr);
        if session.contexts.insert(nsapi, ipv4).is_none()
            && session.contexts.len() == 1
            && let State::Standby { since } = &mut session.state
        {
            *since = now;
        }
    }

    /// Whether another PDP context has this address: one of another MS, or another one of this MS
    /// (clause 28.3.3.0)
    pub fn in_use(&self, ipv4: [u8; 4], issi: u32, nsapi: u8) -> bool {
        self.by_issi
            .iter()
            .any(|(&other, session)| session.contexts.iter().any(|(&n, &address)| address == ipv4 && (other, n) != (issi, nsapi)))
    }

    /// Deactivation of one PDP context, or of all with `None`
    pub fn deactivate(&mut self, issi: u32, nsapi: Option<u8>) {
        if let Some(session) = self.by_issi.get_mut(&issi) {
            self.changed.insert(issi);
            session.contexts.retain(|&n, _| nsapi.is_some_and(|nsapi| n != nsapi));
        }
    }

    /// The MS is being sent to the packet data channel, with an SN-DATA TRANSMIT RESPONSE that has this
    /// receipt
    pub fn accept(&mut self, now: TdmaTime, addr: TetraAddress, receipt: TxReporter) {
        self.changed.insert(addr.ssi);
        self.entry(now, addr).state = State::Ready {
            since: now,
            accept: Some(receipt),
            end_requested: false,
        };
    }

    /// An N-PDU of the MS has arrived, or a part of one
    pub fn received(&mut self, now: TdmaTime, addr: TetraAddress) {
        self.restart_ready_timer(now, addr);
    }

    /// An N-PDU has been handed to the lower layers: SN-DATA with the receipt that tells when it has
    /// arrived, SN-UNITDATA without
    pub fn sending(&mut self, now: TdmaTime, addr: TetraAddress, receipt: Option<TxReporter>) {
        self.restart_ready_timer(now, addr).sending.extend(receipt);
    }

    fn restart_ready_timer(&mut self, now: TdmaTime, addr: TetraAddress) -> &mut Session {
        if !matches!(self.by_issi.get(&addr.ssi), Some(session) if session.is_ready()) {
            self.changed.insert(addr.ssi);
        }
        let session = self.entry(now, addr);
        match &mut session.state {
            State::Ready { since, accept, .. } => {
                *since = now;
                *accept = None;
            }
            // Data means that the MS is on the packet data channel all the same, for example because it
            // has not heard our SN-END OF DATA
            State::Standby { .. } => {
                session.state = State::Ready {
                    since: now,
                    accept: None,
                    end_requested: false,
                }
            }
        }
        session
    }

    /// SN-END OF DATA from an MS that waits for ours. False while data is on its way to the MS: then
    /// [`Sessions::tick`] tells when it is time.
    pub fn end_of_data(&mut self, now: TdmaTime, issi: u32) -> bool {
        if let Some(session) = self.by_issi.get_mut(&issi)
            && !session.sending.is_empty()
            && let State::Ready { end_requested, .. } = &mut session.state
        {
            *end_requested = true;
            return false;
        }
        self.standby(now, issi);
        true
    }

    /// The MS is not on the packet data channel any more, or about to leave it
    pub fn standby(&mut self, now: TdmaTime, issi: u32) {
        if let Some(session) = self.by_issi.get_mut(&issi) {
            self.changed.insert(issi);
            session.state = State::Standby { since: now };
        }
    }

    /// Timers. Returns the MSs that have to be sent an SN-END OF DATA; they are in STANDBY state then.
    pub fn tick(&mut self, now: TdmaTime, is_registered: impl Fn(u32) -> bool) -> Vec<TetraAddress> {
        let mut ended = Vec::new();
        let changed = &mut self.changed;
        self.by_issi.retain(|&issi, session| {
            let was_registered = std::mem::replace(&mut session.registered, is_registered(issi));
            let keep = (session.registered || !was_registered) && session.tick(now, &mut ended);
            if !keep || ended.last().is_some_and(|addr| addr.ssi == issi) {
                changed.insert(issi);
            }
            keep
        });
        ended
    }

    pub fn is_empty(&self) -> bool {
        self.by_issi.is_empty()
    }

    /// Whether the MS can be sent data
    pub fn is_ready(&self, issi: u32) -> bool {
        self.by_issi.get(&issi).is_some_and(Session::is_ready)
    }

    /// The MSs that have changed since the last call. `None`: now in IDLE state.
    pub fn take_changes(&mut self) -> Vec<(u32, Option<SessionView>)> {
        std::mem::take(&mut self.changed)
            .into_iter()
            .map(|issi| (issi, self.by_issi.get(&issi).map(Session::view)))
            .collect()
    }
}

impl Session {
    fn is_ready(&self) -> bool {
        matches!(self.state, State::Ready { .. })
    }

    fn view(&self) -> SessionView {
        SessionView {
            ready: self.is_ready(),
            addresses: self.contexts.values().copied().collect(),
        }
    }

    /// False when the MS is back in IDLE state
    fn tick(&mut self, now: TdmaTime, ended: &mut Vec<TetraAddress>) -> bool {
        let confirmed = self.sending.iter().any(|receipt| receipt.get_state() == TxState::Acknowledged);
        self.sending.retain(|receipt| !receipt.is_in_final_state());

        match &mut self.state {
            State::Standby { since } => !self.contexts.is_empty() && (now.diff(*since) as u32) < STANDBY_TIMER,
            State::Ready {
                since,
                accept,
                end_requested,
            } => {
                // The timer runs from the transmission, an acknowledgement is not awaited (clause
                // 28.2.6.2 note 3)
                if accept.as_ref().is_some_and(TxReporter::has_been_transmitted) {
                    *accept = None;
                    *since = now;
                }
                if confirmed {
                    *since = now;
                }
                // It does not expire while an N-PDU is being transmitted
                if self.sending.is_empty() && (*end_requested || now.diff(*since) as u32 >= READY_TIMER) {
                    // An MS that was never sent the acceptance is not on the channel
                    if accept.is_none() {
                        ended.push(self.addr);
                    }
                    self.state = State::Standby { since: now };
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSI: u32 = 2320972;
    const IP: [u8; 4] = [192, 168, 1, 180];

    struct Cell {
        sessions: Sessions,
        now: TdmaTime,
        registered: bool,
        ended: usize,
    }

    impl Cell {
        fn new() -> Cell {
            Cell {
                sessions: Sessions::default(),
                now: TdmaTime::default(),
                registered: true,
                ended: 0,
            }
        }

        fn with_context() -> Cell {
            let mut cell = Cell::new();
            cell.sessions.activate(cell.now, addr(), 1, IP);
            cell.ticks(1);
            cell
        }

        /// With the MS on the packet data channel
        fn ready() -> Cell {
            let mut cell = Cell::with_context();
            cell.accept().mark_transmitted();
            cell.ticks(1);
            cell
        }

        fn accept(&mut self) -> TxReporter {
            let receipt = TxReporter::new();
            self.sessions.accept(self.now, addr(), receipt.clone());
            receipt
        }

        fn ticks(&mut self, timeslots: u32) {
            for _ in 0..timeslots {
                self.now = self.now.add_timeslots(1);
                let ended = self.sessions.tick(self.now, |_| self.registered);
                assert!(ended.iter().all(|a| *a == addr()));
                self.ended += ended.len();
            }
        }

        fn is_ready(&self) -> bool {
            self.sessions.by_issi.get(&ISSI).is_some_and(Session::is_ready)
        }
    }

    fn addr() -> TetraAddress {
        TetraAddress::issi(ISSI)
    }

    #[test]
    fn address_is_in_use_while_another_context_has_it() {
        let mut cell = Cell::with_context();
        let issi = addr().ssi;
        assert!(!cell.sessions.in_use(IP, issi, 1), "it is the address of this context");
        assert!(cell.sessions.in_use(IP, issi, 2));
        assert!(cell.sessions.in_use(IP, issi + 1, 1));
        assert!(!cell.sessions.in_use([10, 0, 0, 2], issi + 1, 1));
        cell.sessions.deactivate(issi, Some(1));
        assert!(!cell.sessions.in_use(IP, issi + 1, 1));
    }

    #[test]
    fn contexts_live_as_long_as_the_standby_timer() {
        let mut cell = Cell::with_context();
        cell.ticks(STANDBY_TIMER - 2);
        assert!(!cell.sessions.is_empty());
        cell.ticks(1);
        assert!(cell.sessions.is_empty());
        assert_eq!(cell.ended, 0);
    }

    #[test]
    fn the_last_deactivated_context_ends_the_session() {
        let mut cell = Cell::with_context();
        cell.sessions.activate(cell.now, addr(), 2, IP);
        cell.sessions.deactivate(ISSI, Some(1));
        cell.ticks(1);
        assert_eq!(
            cell.sessions.take_changes(),
            [(
                ISSI,
                Some(SessionView {
                    ready: false,
                    addresses: vec![IP]
                })
            )]
        );
        cell.sessions.deactivate(ISSI, Some(2));
        cell.ticks(1);
        assert_eq!(cell.sessions.take_changes(), [(ISSI, None)]);

        let mut cell = Cell::with_context();
        cell.sessions.activate(cell.now, addr(), 2, IP);
        cell.sessions.deactivate(ISSI, None);
        cell.ticks(1);
        assert!(cell.sessions.is_empty());
    }

    #[test]
    fn ready_timer_runs_from_the_transmission_of_the_acceptance() {
        let mut cell = Cell::with_context();
        let receipt = cell.accept();
        cell.ticks(READY_TIMER / 2);
        receipt.mark_transmitted();
        cell.ticks(READY_TIMER);
        assert!(cell.is_ready());
        cell.ticks(1);
        assert!(!cell.is_ready());
        assert_eq!(cell.ended, 1);
        // Once, and the contexts are still there
        cell.ticks(READY_TIMER * 2);
        assert_eq!(cell.ended, 1);
        assert!(!cell.sessions.is_empty());
    }

    #[test]
    fn an_ms_that_was_never_sent_the_acceptance_gets_no_end_of_data() {
        let mut cell = Cell::with_context();
        cell.accept();
        cell.ticks(READY_TIMER);
        assert!(!cell.is_ready());
        assert_eq!(cell.ended, 0);
    }

    #[test]
    fn data_in_either_direction_restarts_the_ready_timer() {
        let mut cell = Cell::ready();
        cell.ticks(READY_TIMER - 1);
        cell.sessions.received(cell.now, addr());
        cell.ticks(READY_TIMER - 1);
        cell.sessions.sending(cell.now, addr(), None);
        cell.ticks(READY_TIMER - 1);
        assert!(cell.is_ready());
        cell.ticks(1);
        assert_eq!((cell.is_ready(), cell.ended), (false, 1));
    }

    #[test]
    fn ready_timer_does_not_expire_during_a_transfer() {
        let mut cell = Cell::ready();
        let receipt = TxReporter::new();
        cell.sessions.sending(cell.now, addr(), Some(receipt.clone()));
        cell.ticks(READY_TIMER * 3);
        assert!(cell.is_ready());
        receipt.mark_transmitted();
        receipt.mark_acknowledged();
        // Restarted by the success
        cell.ticks(READY_TIMER);
        assert!(cell.is_ready());
        cell.ticks(1);
        assert_eq!((cell.is_ready(), cell.ended), (false, 1));

        // A failed one ends the wait without a restart
        let mut cell = Cell::ready();
        let receipt = TxReporter::new();
        cell.sessions.sending(cell.now, addr(), Some(receipt.clone()));
        cell.ticks(READY_TIMER * 3);
        receipt.mark_discarded();
        cell.ticks(1);
        assert_eq!((cell.is_ready(), cell.ended), (false, 1));
    }

    #[test]
    fn end_of_data_from_the_ms_waits_for_a_running_transfer() {
        let mut cell = Cell::ready();
        assert!(cell.sessions.end_of_data(cell.now, ISSI));
        assert!(!cell.is_ready());

        let mut cell = Cell::ready();
        let receipt = TxReporter::new();
        cell.sessions.sending(cell.now, addr(), Some(receipt.clone()));
        assert!(!cell.sessions.end_of_data(cell.now, ISSI));
        cell.ticks(20);
        assert_eq!((cell.is_ready(), cell.ended), (true, 0));
        receipt.mark_transmitted();
        receipt.mark_acknowledged();
        cell.ticks(1);
        assert_eq!((cell.is_ready(), cell.ended), (false, 1));

        // Also answered when nothing is known about the MS
        assert!(Cell::new().sessions.end_of_data(TdmaTime::default(), ISSI));
    }

    #[test]
    fn data_from_an_ms_in_standby_makes_it_ready() {
        let mut cell = Cell::with_context();
        cell.sessions.received(cell.now, addr());
        assert!(cell.is_ready());
        cell.ticks(READY_TIMER);
        assert_eq!((cell.is_ready(), cell.ended), (false, 1));

        // Without a context as well, but then nothing is left of it afterwards
        let mut cell = Cell::new();
        cell.sessions.received(cell.now, addr());
        assert!(cell.is_ready());
        cell.ticks(READY_TIMER + 1);
        assert_eq!(cell.ended, 1);
        assert!(cell.sessions.is_empty());
    }

    #[test]
    fn deregistration_ends_the_session_without_signalling() {
        let mut cell = Cell::ready();
        cell.registered = false;
        cell.ticks(1);
        assert!(cell.sessions.is_empty());
        assert_eq!(cell.ended, 0);

        // An MS that the cell never knew as registered keeps its session
        let mut cell = Cell::new();
        cell.registered = false;
        cell.sessions.activate(cell.now, addr(), 1, IP);
        cell.ticks(10);
        assert!(!cell.sessions.is_empty());
    }

    #[test]
    fn only_changes_are_reported() {
        let mut cell = Cell::ready();
        let ready = SessionView {
            ready: true,
            addresses: vec![IP],
        };
        assert_eq!(cell.sessions.take_changes(), [(ISSI, Some(ready.clone()))]);
        cell.sessions.received(cell.now, addr());
        cell.sessions.sending(cell.now, addr(), None);
        cell.ticks(READY_TIMER - 1);
        assert_eq!(cell.sessions.take_changes(), []);
        cell.ticks(1);
        assert_eq!(cell.sessions.take_changes(), [(ISSI, Some(SessionView { ready: false, ..ready }))]);
    }
}
