//! A planned update or restart of the Brew server, as the Telegram bot reports it.
//!
//! The server announces each step (extension `server-notice`). Instead of "Brew backhaul
//! disconnected" / "connected" the bot posts one message when the update starts and edits it as
//! it goes on: restarting, finished with begin, end and how long the link was down, failed, or
//! rolled back. [`NoticeTracker`] holds that state and says what to post or edit; the alerter
//! does the sending.

use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};

use crate::net_brew::protocol::ServerNoticePhase;

/// A server that announced its restart and is still away after this long is reported as an
/// ordinary outage too (an edited message does not notify anybody).
const OVERDUE: Duration = Duration::from_secs(600);
/// A build that never led to a restart or a result is forgotten after this long.
const STALE: Duration = Duration::from_secs(3 * 3600);
/// After the link is back, the result with the versions may still come this long.
const GRACE: Duration = Duration::from_secs(120);

/// What the message says right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Being built; the server still runs.
    Running,
    /// The server stops now or is away.
    Restarting,
    /// Back, with the new version.
    Finished,
    /// Stopped before the restart; the server kept running.
    Failed,
    /// The new version did not start; the old one runs again.
    RolledBack,
    /// Announced its restart and has not come back.
    Overdue,
}

/// Everything the message shows.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub update: bool,
    pub stage: Stage,
    pub from: String,
    pub to: String,
    pub started: DateTime<Local>,
    pub finished: Option<DateTime<Local>>,
    pub down_since: Option<DateTime<Local>>,
    pub downtime: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Post a new message.
    Post(View),
    /// Edit the message posted for this run (post it if there is none).
    Edit(View),
}

#[derive(Debug, Default, PartialEq)]
pub struct LinkVerdict {
    /// Leave the ordinary "backhaul connected / disconnected" alert out.
    pub suppress: bool,
    pub action: Option<Action>,
}

#[derive(Debug)]
struct Run {
    started_ms: u64,
    last_seq: u64,
    view: View,
    began: Instant,
    down_at: Option<Instant>,
    /// The ordinary "disconnected" alert was left out, so "connected" is left out too.
    hid_down: bool,
    back_at: Option<Instant>,
    overdue_told: bool,
}

#[derive(Debug, Default)]
pub struct NoticeTracker {
    run: Option<Run>,
}

fn wall(ms: u64, fallback: DateTime<Local>) -> DateTime<Local> {
    i64::try_from(ms).ok().and_then(|ms| Local.timestamp_millis_opt(ms).single()).unwrap_or(fallback)
}

impl NoticeTracker {
    /// The view of the run going on, for whoever shows it elsewhere.
    pub fn current(&self) -> Option<&View> {
        self.run.as_ref().map(|r| &r.view)
    }

    /// A notice from the server.
    pub fn on_notice(&mut self, seq: u64, started_ms: u64, update: bool, phase: ServerNoticePhase, from: &str, to: &str, now: Instant, now_wall: DateTime<Local>) -> Option<Action> {
        let same = self.run.as_ref().is_some_and(|r| r.started_ms == started_ms);
        if !same {
            // A result for a run this station never saw start has no message to edit.
            if !matches!(phase, ServerNoticePhase::Building | ServerNoticePhase::Restarting) {
                return None;
            }
            let stage = if phase == ServerNoticePhase::Building { Stage::Running } else { Stage::Restarting };
            let view = View { update, stage, from: from.to_string(), to: to.to_string(), started: wall(started_ms, now_wall), finished: None, down_since: None, downtime: None };
            self.run = Some(Run { started_ms, last_seq: seq, view: view.clone(), began: now, down_at: None, hid_down: false, back_at: None, overdue_told: false });
            return Some(Action::Post(view));
        }
        let run = self.run.as_mut()?;
        if seq <= run.last_seq {
            return None;
        }
        run.last_seq = seq;
        if !from.is_empty() {
            run.view.from = from.to_string();
        }
        if !to.is_empty() {
            run.view.to = to.to_string();
        }
        let before = run.view.clone();
        match phase {
            ServerNoticePhase::Building => {}
            ServerNoticePhase::Restarting => {
                if matches!(run.view.stage, Stage::Running) {
                    run.view.stage = Stage::Restarting;
                }
            }
            ServerNoticePhase::Done => {
                run.view.stage = Stage::Finished;
                run.view.finished.get_or_insert(now_wall);
            }
            ServerNoticePhase::Failed => {
                run.view.stage = Stage::Failed;
                run.view.finished.get_or_insert(now_wall);
                run.back_at.get_or_insert(now);
            }
            ServerNoticePhase::RolledBack => {
                run.view.stage = Stage::RolledBack;
                run.view.finished.get_or_insert(now_wall);
            }
        }
        (run.view != before).then(|| Action::Edit(run.view.clone()))
    }

    /// The Brew link went down or came back.
    pub fn on_link(&mut self, connected: bool, now: Instant, now_wall: DateTime<Local>) -> LinkVerdict {
        let Some(run) = self.run.as_mut() else { return LinkVerdict::default() };
        if !connected {
            if run.down_at.is_some() && run.back_at.is_none() {
                return LinkVerdict { suppress: run.hid_down, action: None };
            }
            // Only a restart the server announced is a planned interruption.
            if run.view.stage != Stage::Restarting {
                return LinkVerdict::default();
            }
            run.down_at = Some(now);
            run.back_at = None;
            run.hid_down = true;
            run.view.down_since = Some(now_wall);
            return LinkVerdict { suppress: true, action: None };
        }
        let Some(down_at) = run.down_at else { return LinkVerdict::default() };
        if run.back_at.is_some() {
            return LinkVerdict { suppress: run.hid_down, action: None };
        }
        run.back_at = Some(now);
        run.view.downtime = Some(now.saturating_duration_since(down_at));
        run.view.finished = Some(now_wall);
        // The result may follow; until it does, back means finished.
        if matches!(run.view.stage, Stage::Restarting | Stage::Overdue) {
            run.view.stage = Stage::Finished;
        }
        // After "not back yet" the ordinary outage alert went out: its "connected" follows.
        let suppress = run.hid_down && !run.overdue_told;
        LinkVerdict { suppress, action: Some(Action::Edit(run.view.clone())) }
    }

    /// Called regularly. `Some` once when an announced restart takes too long: the message is
    /// edited and the caller sends the ordinary outage alert as well.
    pub fn tick(&mut self, now: Instant) -> Option<Action> {
        let run = self.run.as_mut()?;
        if let Some(back) = run.back_at {
            if now.saturating_duration_since(back) > GRACE {
                self.run = None;
            }
            return None;
        }
        if let Some(down) = run.down_at {
            if !run.overdue_told && now.saturating_duration_since(down) > OVERDUE {
                run.overdue_told = true;
                run.view.stage = Stage::Overdue;
                return Some(Action::Edit(run.view.clone()));
            }
            return None;
        }
        if now.saturating_duration_since(run.began) > STALE {
            self.run = None;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ServerNoticePhase::*;

    fn t(base: Instant, s: u64) -> Instant {
        base + Duration::from_secs(s)
    }
    fn w(s: i64) -> DateTime<Local> {
        Local.timestamp_opt(1_797_171_700 + s, 0).unwrap()
    }
    const START: u64 = 1_797_171_700_000;

    #[test]
    fn an_update_is_one_message_from_start_to_downtime() {
        let (mut n, b) = (NoticeTracker::default(), Instant::now());
        let Some(Action::Post(v)) = n.on_notice(1, START, true, Building, "2.0.4", "2.0.5", t(b, 0), w(0)) else { panic!("posts") };
        assert_eq!((v.stage, v.from.as_str(), v.to.as_str(), v.started), (Stage::Running, "2.0.4", "2.0.5", w(0)));
        assert_eq!(n.on_notice(1, START, true, Building, "2.0.4", "2.0.5", t(b, 1), w(1)), None, "the same step again");
        let Some(Action::Edit(v)) = n.on_notice(2, START, true, Restarting, "2.0.4", "2.0.5", t(b, 140), w(140)) else { panic!("edits") };
        assert_eq!(v.stage, Stage::Restarting);
        // The link drops: no "disconnected" alert, nothing to edit yet.
        assert_eq!(n.on_link(false, t(b, 142), w(142)), LinkVerdict { suppress: true, action: None });
        // And comes back 6 s later: no "connected" alert, the message gets begin, end, downtime.
        let back = n.on_link(true, t(b, 148), w(148));
        let Some(Action::Edit(v)) = back.action else { panic!("edits") };
        assert!(back.suppress);
        assert_eq!((v.stage, v.downtime, v.finished, v.down_since), (Stage::Finished, Some(Duration::from_secs(6)), Some(w(148)), Some(w(142))));
        // The server's result after the reconnect changes nothing that shows: no second edit.
        assert_eq!(n.on_notice(3, START, true, Done, "2.0.4", "2.0.5", t(b, 149), w(149)), None);
        assert_eq!(n.tick(t(b, 150)), None);
        assert!(n.current().is_some());
        assert_eq!(n.tick(t(b, 148 + 121)), None);
        assert!(n.current().is_none(), "forgotten after the grace time");
    }

    #[test]
    fn a_failed_build_and_a_rollback_say_so() {
        let (mut n, b) = (NoticeTracker::default(), Instant::now());
        n.on_notice(1, START, true, Building, "2.0.4", "2.0.5", t(b, 0), w(0));
        let Some(Action::Edit(v)) = n.on_notice(2, START, true, Failed, "2.0.4", "2.0.5", t(b, 60), w(60)) else { panic!() };
        assert_eq!((v.stage, v.downtime), (Stage::Failed, None));
        // A drop of the link after that is an ordinary outage.
        assert_eq!(n.on_link(false, t(b, 70), w(70)), LinkVerdict::default());

        let mut n = NoticeTracker::default();
        n.on_notice(1, START, true, Building, "2.0.4", "2.0.5", t(b, 0), w(0));
        n.on_notice(2, START, true, Restarting, "", "", t(b, 100), w(100));
        n.on_link(false, t(b, 102), w(102));
        n.on_link(true, t(b, 190), w(190));
        let Some(Action::Edit(v)) = n.on_notice(3, START, true, RolledBack, "2.0.4", "2.0.5", t(b, 191), w(191)) else { panic!() };
        assert_eq!((v.stage, v.downtime, v.to.as_str()), (Stage::RolledBack, Some(Duration::from_secs(88)), "2.0.5"));
    }

    #[test]
    fn a_restart_posts_once_and_a_late_server_becomes_an_outage() {
        let (mut n, b) = (NoticeTracker::default(), Instant::now());
        let Some(Action::Post(v)) = n.on_notice(1, START, false, Restarting, "2.0.5", "", t(b, 0), w(0)) else { panic!() };
        assert_eq!((v.update, v.stage), (false, Stage::Restarting));
        assert!(n.on_link(false, t(b, 2), w(2)).suppress);
        assert_eq!(n.tick(t(b, 500)), None);
        let Some(Action::Edit(v)) = n.tick(t(b, 603)) else { panic!("overdue") };
        assert_eq!(v.stage, Stage::Overdue);
        assert_eq!(n.tick(t(b, 700)), None, "told once");
        // It comes back after all: the message is finished, and "connected" is no longer hidden.
        let back = n.on_link(true, t(b, 900), w(900));
        assert!(!back.suppress);
        assert!(matches!(back.action, Some(Action::Edit(View { stage: Stage::Finished, .. }))));
    }

    #[test]
    fn nothing_without_a_run_and_no_result_for_an_unseen_one() {
        let (mut n, b) = (NoticeTracker::default(), Instant::now());
        assert_eq!(n.on_link(false, b, w(0)), LinkVerdict::default());
        assert_eq!(n.on_link(true, b, w(0)), LinkVerdict::default());
        assert_eq!(n.on_notice(9, START, true, Done, "2.0.4", "2.0.5", b, w(0)), None, "the station was not there when it started");
        assert_eq!(n.tick(b), None);
        // A drop while it is only being built is not planned.
        n.on_notice(1, START, true, Building, "", "", b, w(0));
        assert_eq!(n.on_link(false, t(b, 5), w(5)), LinkVerdict::default());
        // A build that never ends is forgotten.
        assert_eq!(n.tick(t(b, 3 * 3600 + 1)), None);
        assert!(n.current().is_none());
    }
}
