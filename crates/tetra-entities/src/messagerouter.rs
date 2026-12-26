use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tetra_config::bluestation::SharedConfig;
use tetra_core::{Sap, TdmaTime, tetra_entities::TetraEntity};
use tetra_saps::SapMsg;

use crate::TetraEntityTrait;

/// Env escape hatch: `FLOWSTATION_PANIC_FATAL=1` restores the old fail-fast behaviour (the panic
/// is re-raised and takes the process down) so a panic can't hide during development.
static PANIC_FATAL: OnceLock<bool> = OnceLock::new();

fn panic_is_fatal() -> bool {
    *PANIC_FATAL.get_or_init(|| {
        std::env::var_os("FLOWSTATION_PANIC_FATAL").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

fn panic_reason(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// Blast-radius containment for one entity callback.
///
/// Entities run directly on the core loop with no unwind boundary, so any panic on the
/// processing path used to exit the whole process (code 101) — one malformed PDU killed the
/// cell. Catching here degrades that to a dropped message. The entity's internal state may be
/// inconsistent afterwards, but a degraded entity beats a dead base station.
///
/// Bugs stay visible: the default panic hook has already printed the message + backtrace by the
/// time we get control, we log loudly with the entity/SAP identity, and every catch is counted
/// in the health registry so a cell quietly swallowing PDUs still surfaces as unhealthy.
///
/// No-panic path: `catch_unwind` only installs a landing pad, so normal ticks are unchanged and
/// allocation-free.
#[inline]
fn guard_entity(entity: TetraEntity, what: &str, sap: Option<Sap>, f: impl FnOnce()) {
    // AssertUnwindSafe: the entity and the message queue are &mut and can be left mid-update by
    // the unwind — that is exactly the trade-off documented above, not an oversight.
    let Err(payload) = catch_unwind(AssertUnwindSafe(f)) else {
        return;
    };

    if panic_is_fatal() {
        std::panic::resume_unwind(payload);
    }

    crate::health::registry().note_caught_panic();
    tracing::error!(
        "PANIC caught in entity {:?} during {} (sap {:?}): {} — message dropped, entity state may be inconsistent",
        entity,
        what,
        sap,
        panic_reason(&*payload)
    );
}

#[derive(Default)]
pub enum MessagePrio {
    Immediate,
    #[default]
    Normal,
}

pub struct MessageQueue {
    messages: VecDeque<SapMsg>,
}

impl MessageQueue {
    pub fn new() -> Self {
        Self { messages: VecDeque::new() }
    }

    pub fn push_back(&mut self, message: SapMsg) {
        self.messages.push_back(message);
    }

    pub fn push_prio(&mut self, message: SapMsg, prio: MessagePrio) {
        match prio {
            MessagePrio::Immediate => {
                // Insert at the front for immediate processing
                self.messages.push_front(message);
            }
            MessagePrio::Normal => {
                // Insert at the back for normal processing
                self.messages.push_back(message);
            }
        }
    }

    pub fn pop_front(&mut self) -> Option<SapMsg> {
        self.messages.pop_front()
    }
}

/// A change to the entity set of a running router, applied at the start of its next tick.
pub enum RouterCommand {
    /// Put an entity in its slot, replacing the one there.
    Register(Box<dyn TetraEntityTrait>),
    /// Empty a slot.
    Remove(TetraEntity),
}

/// Handle to send [`RouterCommand`]s to a router that runs on another thread.
#[derive(Clone, Default)]
pub struct RouterMailbox(Arc<std::sync::Mutex<Vec<RouterCommand>>>);

impl RouterMailbox {
    pub fn send(&self, command: RouterCommand) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(command);
    }

    fn take(&self) -> Vec<RouterCommand> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// How often a message for an entity that is not registered is logged before the router goes
/// quiet about that entity. Without a radio (setup mode, SDR not opened) LMAC addresses the
/// missing PHY in every timeslot, which used to fill the journal.
const MISSING_ENTITY_LOG_LIMIT: u32 = 10;

/// One TDMA timeslot: 85/6 ms (TS 100 392-2 V3.10.1 clause 9.3.3).
const TIMESLOT: Duration = Duration::from_nanos(14_166_667);

/// Keeps the loop at one tick per timeslot when no PHY does it.
///
/// The PHY blocks on the SDR for every timeslot, which is what paces the stack. Without one the
/// loop used to run as fast as a CPU core allows, and every timer in the stack ran ahead of the
/// clock with it.
struct TickPacer {
    next: Instant,
}

impl TickPacer {
    fn new() -> Self {
        Self { next: Instant::now() + TIMESLOT }
    }

    /// Sleeps until the next timeslot is due. After a stall of more than a second the schedule
    /// starts again from now, so the loop does not run a burst of ticks to catch up.
    fn wait(&mut self) {
        let now = Instant::now();
        if self.next > now {
            std::thread::sleep(self.next - now);
        } else if now - self.next > Duration::from_secs(1) {
            self.next = now;
        }
        self.next += TIMESLOT;
    }
}

pub struct MessageRouter {
    /// Entity changes waiting for the next tick (live configuration reload).
    mailbox: RouterMailbox,
    /// While currently unused by the MessageRouter, this may change in the future
    /// As such, we provide the MessageRouter with a copy of the SharedConfig.
    /// `None` only in unit tests, which need a router without a full stack config.
    _config: Option<SharedConfig>,
    entities: HashMap<TetraEntity, Box<dyn TetraEntityTrait>>,
    msg_queue: MessageQueue,

    /// The current TDMA time, if applicable.
    /// For Bs mode, this is always available
    /// For Ms/Mon mode, it is recovered from a received SYNC frame and communicated in a different way
    ts: TdmaTime,

    /// Messages dropped per destination that is not registered; see [`MISSING_ENTITY_LOG_LIMIT`].
    missing_entities: HashMap<TetraEntity, u32>,
    /// Set when no PHY paces the loop; see [`MessageRouter::pace_without_phy`].
    pacer: Option<TickPacer>,
}

impl MessageRouter {
    pub fn new(config: SharedConfig) -> Self {
        Self {
            mailbox: RouterMailbox::default(),
            entities: HashMap::new(),
            msg_queue: MessageQueue { messages: VecDeque::new() },
            _config: Some(config),
            ts: TdmaTime::default(),
            missing_entities: HashMap::new(),
            pacer: None,
        }
    }

    /// Router with no config, for unit tests that only exercise dispatch.
    #[cfg(test)]
    fn new_bare() -> Self {
        Self {
            mailbox: RouterMailbox::default(),
            entities: HashMap::new(),
            msg_queue: MessageQueue { messages: VecDeque::new() },
            _config: None,
            ts: TdmaTime::default(),
            missing_entities: HashMap::new(),
            pacer: None,
        }
    }

    /// For BS mode, sets global TDMA time
    /// Incremented each tick and passed to entities in tick() function
    pub fn set_dl_time(&mut self, ts: TdmaTime) {
        self.ts = ts;
    }

    /// Handle for changing this router's entities from another thread while it runs.
    pub fn mailbox(&self) -> RouterMailbox {
        self.mailbox.clone()
    }

    fn apply_mailbox(&mut self) {
        for command in self.mailbox.take() {
            match command {
                RouterCommand::Register(entity) => self.register_entity(entity),
                RouterCommand::Remove(slot) => {
                    tracing::debug!("remove_entity {:?}", slot);
                    self.entities.remove(&slot);
                }
            }
        }
    }

    /// Runs the loop at one tick per timeslot from now on. For a station whose primary cell has
    /// no PHY (setup mode, or the SDR did not open): the dashboard and the network links keep
    /// running, and nothing else would pace the loop.
    pub fn pace_without_phy(&mut self) {
        self.pacer = Some(TickPacer::new());
    }

    /// Counts a message for an entity that is not registered and says whether to log it:
    /// the first [`MISSING_ENTITY_LOG_LIMIT`] per entity are, the rest are dropped quietly.
    /// `Some(true)` marks the last one that is logged.
    fn note_missing_entity(&mut self, dest: TetraEntity) -> Option<bool> {
        let count = self.missing_entities.entry(dest).or_insert(0);
        *count = count.saturating_add(1);
        (*count <= MISSING_ENTITY_LOG_LIMIT).then_some(*count == MISSING_ENTITY_LOG_LIMIT)
    }

    pub fn register_entity(&mut self, entity: Box<dyn TetraEntityTrait>) {
        let comp_type = entity.entity();
        tracing::debug!("register_entity {:?}", comp_type);
        // Registered (again): a later absence of this entity is worth logging anew.
        self.missing_entities.remove(&comp_type);
        self.entities.insert(comp_type, entity);
    }

    /// Returns a mut ref to a component of the requested type
    pub fn get_entity(&mut self, comp: TetraEntity) -> Option<&mut dyn TetraEntityTrait> {
        self.entities.get_mut(&comp).map(|entity| entity.as_mut())
    }

    pub fn submit_message(&mut self, message: SapMsg) {
        tracing::debug!(
            "submit_message {:?}: {:?} -> {:?}",
            message.get_sap(),
            message.get_source(),
            message.get_dest()
        );
        self.msg_queue.push_back(message);
    }

    pub fn deliver_message(&mut self) {
        let message = self.msg_queue.pop_front();
        if let Some(message) = message {
            tracing::debug!(
                "deliver_message: got {:?}: {:?} -> {:?}",
                message.get_sap(),
                message.get_source(),
                message.get_dest()
            );

            // Determine the destination entity
            let dest = message.get_dest();

            // Check if the destination entity registered and deliver if found
            if let Some(entity) = self.entities.get_mut(dest) {
                let dest_id = *dest;
                let sap = *message.get_sap();
                let queue = &mut self.msg_queue;
                guard_entity(dest_id, "rx_prim", Some(sap), move || entity.rx_prim(queue, message));
            } else {
                let dest = *dest;
                if let Some(last) = self.note_missing_entity(dest) {
                    tracing::warn!(
                        "deliver_message: entity {:?} not found for {:?}: {:?} -> {:?}{}",
                        dest,
                        message.get_sap(),
                        message.get_source(),
                        message.get_dest(),
                        if last { " (further messages for this entity are dropped without a log line)" } else { "" }
                    );
                }
            }
        }
    }

    pub fn deliver_all_messages(&mut self) {
        while !self.msg_queue.messages.is_empty() {
            self.deliver_message();
        }
    }

    pub fn get_msgqueue_len(&self) -> usize {
        self.msg_queue.messages.len()
    }

    pub fn tick_start(&mut self) {
        self.apply_mailbox();
        // tracing::info!("--- tick dl {} ul {} txdl {} ----------------------------",
        //     self.ts, self.ts.add_timeslots(-2), self.ts.add_timeslots(MACSCHED_TX_AHEAD as i32));
        tracing::info!("--- tick dl {} ----------------------------", self.ts);

        // Call tick on all entities
        let ts = self.ts;
        for entity in self.entities.values_mut() {
            let entity_id = entity.entity();
            let queue = &mut self.msg_queue;
            guard_entity(entity_id, "tick_start", None, move || entity.tick_start(queue, ts));
        }
    }

    /// Executes all end-of-tick functions:
    /// - LLC sends down all outstanding BL-ACKs
    /// - UMAC finalizes any resources for ts and sends down to LMAC
    ///
    pub fn tick_end(&mut self) {
        tracing::debug!("############################ end-of-tick ############################");

        let ts = self.ts;

        // Llc should send down outstanding BL-ACKs
        let target = TetraEntity::Llc;
        if let Some(entity) = self.entities.get_mut(&target) {
            tracing::trace!("tick_end for entity {:?}", target);
            let queue = &mut self.msg_queue;
            guard_entity(target, "tick_end", None, move || {
                entity.tick_end(queue, ts);
            });
        }
        self.deliver_all_messages();

        // Umac should finalize any resources and send down to Lmac
        let target = TetraEntity::Umac;
        if let Some(entity) = self.entities.get_mut(&target) {
            tracing::trace!("tick_end for entity {:?}", target);
            let queue = &mut self.msg_queue;
            guard_entity(target, "tick_end", None, move || {
                entity.tick_end(queue, ts);
            });
        }
        self.deliver_all_messages();

        // Then call tick_end on all other entities
        for entity in self.entities.values_mut() {
            let entity_id = entity.entity();
            if entity_id == TetraEntity::Llc || entity_id == TetraEntity::Umac {
                continue;
            }
            let queue = &mut self.msg_queue;
            guard_entity(entity_id, "tick_end", None, move || {
                entity.tick_end(queue, ts);
            });
        }
        self.deliver_all_messages();

        // Increment the TDMA time if set
        self.ts = self.ts.add_timeslots(1);
    }

    /// Runs the full stack either forever or for a specified number of ticks.
    /// If `running` is provided, the loop will exit when the flag is set to false
    /// (e.g. by a Ctrl+C signal handler), allowing entities to be dropped cleanly.
    pub fn run_stack(&mut self, num_ticks: Option<usize>, running: Option<Arc<AtomicBool>>) {
        let mut ticks: usize = 0;

        loop {
            // Check if we've been asked to stop (e.g. Ctrl+C)
            if let Some(ref flag) = running {
                if !flag.load(Ordering::Relaxed) {
                    eprintln!("\n[INFO] Shutting down gracefully...");
                    break;
                }
            }

            // Health watchdog: stamp that the core loop is alive this tick (lock-free atomic).
            // Only the primary cell feeds it, so another cell's ticks can't mask a primary stall.
            if crate::cell_context::is_primary() {
                crate::health::registry().note_tick();
            }

            // Send tick_start event
            self.tick_start();

            // Deliver messages until queue empty
            while self.get_msgqueue_len() > 0 {
                self.deliver_all_messages();
            }

            // Send tick_end event and process final messages
            self.tick_end();

            // No PHY: wait for the next timeslot here, as the SDR read would.
            if let Some(pacer) = self.pacer.as_mut() {
                pacer.wait();
            }

            // Check if we should stop
            ticks += 1;
            if let Some(num_ticks) = num_ticks {
                if ticks >= num_ticks {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tetra_saps::sapmsg::SapMsgInner;
    use tetra_saps::tnmm::TnmmTestDemand;

    use super::*;

    /// Entity that panics on every message (and optionally on tick_start), like a decoder
    /// tripping over a malformed PDU.
    struct FlakyEntity {
        id: TetraEntity,
        seen: Arc<AtomicUsize>,
        panic_on_rx: bool,
        panic_on_tick: bool,
    }

    impl TetraEntityTrait for FlakyEntity {
        fn entity(&self) -> TetraEntity {
            self.id
        }

        fn rx_prim(&mut self, _queue: &mut MessageQueue, _message: SapMsg) {
            self.seen.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_rx {
                panic!("synthetic malformed PDU");
            }
        }

        fn tick_start(&mut self, _queue: &mut MessageQueue, _ts: TdmaTime) {
            if self.panic_on_tick {
                panic!("synthetic tick_start panic");
            }
        }
    }

    fn test_msg(dest: TetraEntity) -> SapMsg {
        SapMsg::new(
            Sap::TnmmSap,
            TetraEntity::User,
            dest,
            SapMsgInner::TnmmTestDemand(TnmmTestDemand { issi: 1 }),
        )
    }

    /// Without a radio LMAC addresses the missing PHY in every timeslot. Only the first few of
    /// those are logged, the count starts again once the entity was registered, and another
    /// missing entity has its own count.
    #[test]
    fn a_missing_entity_is_logged_a_few_times_only() {
        let mut router = MessageRouter::new_bare();
        let logged: Vec<Option<bool>> = (0..25).map(|_| router.note_missing_entity(TetraEntity::Phy)).collect();
        assert_eq!(logged.iter().filter(|l| l.is_some()).count(), MISSING_ENTITY_LOG_LIMIT as usize);
        assert!(logged[..9].iter().all(|l| *l == Some(false)), "the first lines carry no closing remark");
        assert_eq!(logged[9], Some(true), "the last logged line says that the rest is dropped quietly");
        assert!(logged[10..].iter().all(|l| l.is_none()));
        assert_eq!(router.note_missing_entity(TetraEntity::Brew), Some(false), "each entity has its own count");

        // The real path: messages to nobody are dropped and counted, and do not stop the loop.
        for _ in 0..40 {
            router.submit_message(test_msg(TetraEntity::Lmac));
        }
        router.deliver_all_messages();
        assert_eq!(router.get_msgqueue_len(), 0);
        assert_eq!(router.missing_entities[&TetraEntity::Lmac], 40);

        let seen = Arc::new(AtomicUsize::new(0));
        router.register_entity(Box::new(FlakyEntity { id: TetraEntity::Phy, seen: seen.clone(), panic_on_rx: false, panic_on_tick: false }));
        router.submit_message(test_msg(TetraEntity::Phy));
        router.deliver_all_messages();
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        router.apply_mailbox();
        router.mailbox().send(RouterCommand::Remove(TetraEntity::Phy));
        router.apply_mailbox();
        assert_eq!(router.note_missing_entity(TetraEntity::Phy), Some(false), "gone again: logged anew");
    }

    /// With no PHY to block on, the loop runs one tick per timeslot instead of as fast as a core
    /// allows. A router that was not told so (every test, every cell with a radio) is not slowed.
    #[test]
    fn the_loop_keeps_the_timeslot_rate_without_a_phy() {
        const TICKS: usize = 30;
        let mut free = MessageRouter::new_bare();
        let started = Instant::now();
        free.run_stack(Some(TICKS), None);
        let unpaced = started.elapsed();
        assert!(unpaced < TIMESLOT * (TICKS as u32) / 2, "an unpaced router must not sleep ({unpaced:?})");

        let mut paced = MessageRouter::new_bare();
        paced.pace_without_phy();
        let started = Instant::now();
        paced.run_stack(Some(TICKS), None);
        let took = started.elapsed();
        assert!(took >= TIMESLOT * (TICKS as u32 - 1), "{TICKS} ticks took only {took:?}");
        assert!(took < TIMESLOT * (TICKS as u32) + Duration::from_secs(2), "{TICKS} ticks took {took:?}");
    }

    /// The pacer follows the clock, not the sleeps: time lost in one tick is made up in the next,
    /// and after a long stall it starts again from now instead of running a burst of ticks.
    #[test]
    fn the_pacer_follows_the_clock() {
        let mut pacer = TickPacer::new();
        let started = Instant::now();
        std::thread::sleep(TIMESLOT * 3);
        for _ in 0..6 {
            pacer.wait();
        }
        let took = started.elapsed();
        assert!(took >= TIMESLOT * 6 && took < TIMESLOT * 6 + Duration::from_secs(2), "six ticks took {took:?}");

        pacer.next = Instant::now() - Duration::from_secs(5);
        let before = Instant::now();
        pacer.wait();
        let due = pacer.next;
        assert!(due >= before + TIMESLOT, "a long stall: the schedule starts again from now, no burst of ticks");
        pacer.wait();
        assert!(Instant::now() >= due, "the next tick waits for its timeslot again");
    }

    /// A panicking entity must degrade to a dropped message, not to a dead cell: the loop keeps
    /// An entity sent through the mailbox is in place after the next tick start, and can be
    /// removed the same way.
    #[test]
    fn mailbox_registers_and_removes_entities_between_ticks() {
        let mut router = MessageRouter::new_bare();
        let mailbox = router.mailbox();
        mailbox.send(RouterCommand::Register(Box::new(FlakyEntity {
            id: TetraEntity::Brew,
            seen: Arc::new(AtomicUsize::new(0)),
            panic_on_rx: false,
            panic_on_tick: false,
        })));
        assert!(router.get_entity(TetraEntity::Brew).is_none(), "not before a tick");
        router.tick_start();
        assert!(router.get_entity(TetraEntity::Brew).is_some());
        mailbox.send(RouterCommand::Remove(TetraEntity::Brew));
        router.tick_start();
        assert!(router.get_entity(TetraEntity::Brew).is_none());
    }

    /// running, the healthy entity still gets its message, and the catch is counted.
    #[test]
    fn panicking_entity_does_not_kill_the_loop() {
        let bad_seen = Arc::new(AtomicUsize::new(0));
        let good_seen = Arc::new(AtomicUsize::new(0));

        let mut router = MessageRouter::new_bare();
        router.register_entity(Box::new(FlakyEntity {
            id: TetraEntity::Mm,
            seen: bad_seen.clone(),
            panic_on_rx: true,
            panic_on_tick: true,
        }));
        router.register_entity(Box::new(FlakyEntity {
            id: TetraEntity::Cmce,
            seen: good_seen.clone(),
            panic_on_rx: false,
            panic_on_tick: false,
        }));

        // Counter is process-global; compare deltas.
        let before = crate::health::registry().caught_panics();

        // Two full ticks: tick_start panics once per tick, rx_prim once per delivered message.
        for _ in 0..2 {
            router.tick_start();
            router.submit_message(test_msg(TetraEntity::Mm));
            router.submit_message(test_msg(TetraEntity::Cmce));
            router.deliver_all_messages();
            router.tick_end();
        }

        // The loop survived and the healthy entity was served both times.
        assert_eq!(good_seen.load(Ordering::SeqCst), 2);
        assert_eq!(bad_seen.load(Ordering::SeqCst), 2);

        // 2 × tick_start + 2 × rx_prim caught panics.
        assert_eq!(crate::health::registry().caught_panics(), before + 4);
    }
}
