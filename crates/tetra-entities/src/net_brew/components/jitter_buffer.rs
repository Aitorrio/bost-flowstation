use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use uuid::Uuid;

/// Minimum playout buffer depth in frames.
const BREW_JITTER_MIN_FRAMES: usize = 2;
/// Default playout buffer depth in frames.
const BREW_JITTER_BASE_FRAMES: usize = 4;
/// Maximum adaptive playout target depth in frames.
const BREW_JITTER_TARGET_MAX_FRAMES: usize = 12;
/// Maximum queued frames kept per call before oldest frames are dropped.
const BREW_JITTER_MAX_FRAMES: usize = 24;
/// One TDMA frame in microseconds (~56.67 ms): the playout rate, and the interval at which a
/// FlowStation forwards uplink speech (frames 1-17).
const BREW_TDMA_FRAME_US: f64 = 56_667.0;
/// Receive intervals a clean stream can show: one TDMA frame, the 60 ms speech-frame cadence
/// most other sources send at (17 frames per 1.02 s multiframe either way), and the gap over
/// frame 18 when the source is a FlowStation, which carries no uplink traffic in frame 18.
/// Jitter is the distance to the nearest of these, so a perfectly timed stream reads ~0 ms
/// whichever cadence it uses (measuring against 56.67 ms alone read ~3.3 ms for any stream).
const BREW_CLEAN_INTERVALS_US: [f64; 4] = [BREW_TDMA_FRAME_US, 60_000.0, 2.0 * BREW_TDMA_FRAME_US, 120_000.0];
/// Warn threshold for excessive adaptive playout depth.
const BREW_JITTER_WARN_TARGET_FRAMES: usize = 8;
/// Underruns within one call before they are reported as a warning; fewer are logged at INFO.
const BREW_JITTER_WARN_UNDERRUNS: u64 = 3;
/// Rate-limit warning logs per call.
const BREW_JITTER_WARN_INTERVAL: Duration = Duration::from_secs(5);
/// A buffer that ran dry and gets media again within this time had a dropout (late or lost
/// frames). Media resuming later is a new talk spurt after a pause (end of an over, a pause in
/// an individual call), not an underrun.
const BREW_JITTER_DROPOUT_MAX_GAP: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct JitterFrame {
    pub rx_seq: u64,
    pub rx_at: Instant,
    pub acelp_data: Vec<u8>,
}

/// How a call's playout looks, as reported by [`VoiceJitterBuffer::health_report`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitterHealth {
    /// One or two dropouts in this call: worth a line in the journal, not an alert.
    Dropout,
    /// Repeated dropouts in this call.
    RepeatedDropouts,
    /// The adaptive playout depth is elevated because packets arrive unevenly.
    HighJitter,
}

#[derive(Debug, Default)]
pub struct VoiceJitterBuffer {
    frames: VecDeque<JitterFrame>,
    next_rx_seq: u64,
    started: bool,
    target_frames: usize,
    prev_rx_at: Option<Instant>,
    jitter_us_ewma: f64,
    underrun_boost: usize,
    stable_pops: u32,
    dropped_overflow: u64,
    underruns: u64,
    /// When playout found the buffer empty. Whether that was an underrun is only known once
    /// media arrives again: soon after (a dropout) or not at all / much later (the stream
    /// simply ended or paused). Counting it at the pop made every over that ended before
    /// GROUP_IDLE look like an underrun.
    starved_at: Option<Instant>,
    /// Value of `underruns` at the time of the last report. Used so we only report again
    /// when *new* underruns have occurred since — `underruns` is cumulative, so gating on
    /// `underruns != 0` would spam the log forever after a single transient underrun.
    last_warn_underruns: u64,
    last_warn_at: Option<Instant>,
    initial_latency_frames: usize,
}

impl VoiceJitterBuffer {
    pub fn with_initial_latency(initial_latency_frames: usize) -> Self {
        let initial = initial_latency_frames.min(BREW_JITTER_TARGET_MAX_FRAMES - BREW_JITTER_MIN_FRAMES);
        Self {
            target_frames: BREW_JITTER_BASE_FRAMES + initial,
            initial_latency_frames: initial,
            ..Default::default()
        }
    }

    pub fn push(&mut self, acelp_data: Vec<u8>) {
        self.push_at(acelp_data, Instant::now());
    }

    fn push_at(&mut self, acelp_data: Vec<u8>, now: Instant) {
        if self.target_frames == 0 {
            self.target_frames = BREW_JITTER_BASE_FRAMES + self.initial_latency_frames;
        }
        if let Some(starved_at) = self.starved_at.take() {
            if now.duration_since(starved_at) <= BREW_JITTER_DROPOUT_MAX_GAP {
                self.underruns += 1;
                self.underrun_boost = (self.underrun_boost + 1).min(4);
                self.stable_pops = 0;
            }
        }
        // A gap longer than a dropout is a pause between talk spurts: it says nothing about
        // how evenly packets arrive, and one such sample used to inflate the target for seconds.
        if let Some(prev) = self
            .prev_rx_at
            .filter(|prev| now.duration_since(*prev) <= BREW_JITTER_DROPOUT_MAX_GAP)
        {
            let delta_us = now.duration_since(prev).as_micros() as f64;
            let deviation_us = BREW_CLEAN_INTERVALS_US
                .iter()
                .map(|clean| (delta_us - clean).abs())
                .fold(f64::INFINITY, f64::min);
            self.jitter_us_ewma += (deviation_us - self.jitter_us_ewma) / 16.0;
        }
        self.prev_rx_at = Some(now);

        let frame = JitterFrame {
            rx_seq: self.next_rx_seq,
            rx_at: now,
            acelp_data,
        };
        self.next_rx_seq = self.next_rx_seq.wrapping_add(1);
        self.frames.push_back(frame);
        while self.frames.len() > BREW_JITTER_MAX_FRAMES {
            self.frames.pop_front();
            self.dropped_overflow += 1;
        }
        self.recompute_target();
    }

    pub fn pop_ready(&mut self) -> Option<JitterFrame> {
        self.pop_ready_at(Instant::now())
    }

    fn pop_ready_at(&mut self, now: Instant) -> Option<JitterFrame> {
        if self.target_frames == 0 {
            self.target_frames = BREW_JITTER_BASE_FRAMES + self.initial_latency_frames;
        }

        if !self.started {
            if self.frames.len() < self.target_frames {
                return None;
            }
            self.started = true;
        }

        match self.frames.pop_front() {
            Some(frame) => {
                if self.frames.len() >= self.target_frames {
                    self.stable_pops = self.stable_pops.saturating_add(1);
                    if self.stable_pops >= 80 {
                        self.stable_pops = 0;
                        if self.underrun_boost > 0 {
                            self.underrun_boost -= 1;
                            self.recompute_target();
                        }
                    }
                } else {
                    self.stable_pops = 0;
                }
                Some(frame)
            }
            None => {
                // Refill to the target before playing again; the next push decides whether
                // this was an underrun.
                self.started = false;
                self.starved_at = Some(now);
                None
            }
        }
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames.max(BREW_JITTER_MIN_FRAMES)
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Pop a frame unconditionally — used when draining after GROUP_IDLE.
    /// Unlike pop_ready, this does not wait for target_frames to accumulate;
    /// it returns None only when the buffer is truly empty.
    pub fn pop_drain(&mut self) -> Option<JitterFrame> {
        self.frames.pop_front()
    }

    /// Allow immediate playout after migrating a pending-tail into a new call (skip fill).
    pub fn force_started(&mut self) {
        if !self.frames.is_empty() {
            self.started = true;
        }
    }

    fn recompute_target(&mut self) {
        let jitter_component = ((self.jitter_us_ewma * 2.0) / BREW_TDMA_FRAME_US).ceil() as usize;
        let target = BREW_JITTER_BASE_FRAMES + self.initial_latency_frames + jitter_component + self.underrun_boost;
        self.target_frames = target.clamp(BREW_JITTER_MIN_FRAMES, BREW_JITTER_TARGET_MAX_FRAMES);
    }

    /// Whether the call's playout needs a log line now, rate-limited per call. Reported when the
    /// target depth is elevated, or when *new* underruns have occurred since the last report.
    fn health_report(&mut self, now: Instant) -> Option<JitterHealth> {
        if let Some(last_warn) = self.last_warn_at {
            if now.duration_since(last_warn) < BREW_JITTER_WARN_INTERVAL {
                return None;
            }
        }
        let new_underruns = self.underruns != self.last_warn_underruns;
        let health = if new_underruns && self.underruns >= BREW_JITTER_WARN_UNDERRUNS {
            JitterHealth::RepeatedDropouts
        } else if self.target_frames() >= BREW_JITTER_WARN_TARGET_FRAMES {
            JitterHealth::HighJitter
        } else if new_underruns {
            JitterHealth::Dropout
        } else {
            return None;
        };
        self.last_warn_at = Some(now);
        self.last_warn_underruns = self.underruns;
        Some(health)
    }

    /// Log the call's playout health. Single dropouts are INFO. Repeated dropouts and high jitter
    /// are WARN (which also goes out as a station alert) when `may_warn` is set, else INFO with
    /// the same text, so the caller can allow one alert per talker. Returns whether it warned.
    /// `issi` is the talker, `gssi` the group.
    pub fn maybe_warn_unhealthy(&mut self, uuid: Uuid, issi: u32, gssi: u32, may_warn: bool) -> bool {
        let Some(health) = self.health_report(Instant::now()) else {
            return false;
        };
        let jitter_ms = self.jitter_us_ewma / 1000.0;
        let (target, queue, underruns, drops) = (self.target_frames(), self.frames.len(), self.underruns, self.dropped_overflow);
        let what = match health {
            JitterHealth::Dropout => "voice dropout",
            JitterHealth::RepeatedDropouts => "repeated voice dropouts",
            JitterHealth::HighJitter => "high jitter",
        };
        let warn = may_warn && health != JitterHealth::Dropout;
        if warn {
            tracing::warn!(
                "BrewEntity: {} on uuid={} issi={} gssi={} jitter_ms={:.1} underruns={} target_frames={} queue={} overflow_drops={}",
                what,
                uuid,
                issi,
                gssi,
                jitter_ms,
                underruns,
                target,
                queue,
                drops
            );
        } else {
            tracing::info!(
                "BrewEntity: {} on uuid={} issi={} gssi={} jitter_ms={:.1} underruns={} target_frames={} queue={} overflow_drops={}",
                what,
                uuid,
                issi,
                gssi,
                jitter_ms,
                underruns,
                target,
                queue,
                drops
            );
        }
        warn
    }
}

impl VoiceJitterBuffer {
    /// Flush all buffered frames immediately, returning the count of dropped frames.
    /// Called on speaker change or circuit teardown to prevent stale audio playout.
    pub fn flush(&mut self) -> usize {
        let count = self.frames.len();
        self.frames.clear();
        self.started = false;
        self.starved_at = None;
        self.prev_rx_at = None;
        self.underrun_boost = 0;
        self.stable_pops = 0;
        // Reset target to base — fresh start for new speaker
        self.target_frames = BREW_JITTER_BASE_FRAMES + self.initial_latency_frames;
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(56_667);

    /// Feed `n` frames every `interval` and play one out per TDMA frame in between, like the
    /// entity does. Returns the time after the last step.
    fn run(buf: &mut VoiceJitterBuffer, mut t: Instant, n: usize, interval: Duration) -> Instant {
        let mut next_pop = t;
        for _ in 0..n {
            buf.push_at(vec![0; 35], t);
            t += interval;
            while next_pop < t {
                buf.pop_ready_at(next_pop);
                next_pop += FRAME;
            }
        }
        t
    }

    /// Play out until the buffer runs dry, as at the end of an over.
    fn drain(buf: &mut VoiceJitterBuffer, mut t: Instant) -> Instant {
        while buf.pop_ready_at(t).is_some() {
            t += FRAME;
        }
        t
    }

    #[test]
    fn stream_end_is_not_an_underrun() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let t = run(&mut buf, Instant::now(), 50, Duration::from_millis(60));
        let t = drain(&mut buf, t);
        // GROUP_IDLE comes late; playout keeps polling the empty buffer.
        for i in 0..10 {
            buf.pop_ready_at(t + FRAME * i);
        }
        assert_eq!(buf.underruns, 0);
        assert_eq!(buf.health_report(t + Duration::from_secs(1)), None);
    }

    #[test]
    fn new_talk_spurt_after_a_pause_is_not_an_underrun() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let t = run(&mut buf, Instant::now(), 30, Duration::from_millis(60));
        let t = drain(&mut buf, t);
        run(&mut buf, t + Duration::from_secs(3), 30, Duration::from_millis(60));
        assert_eq!(buf.underruns, 0);
        assert_eq!(buf.target_frames(), BREW_JITTER_BASE_FRAMES, "the pause is not jitter");
    }

    #[test]
    fn media_resuming_soon_after_running_dry_is_an_underrun() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let t = run(&mut buf, Instant::now(), 30, Duration::from_millis(60));
        let t = drain(&mut buf, t);
        let target_before = buf.target_frames();
        run(&mut buf, t + Duration::from_millis(200), 5, Duration::from_millis(60));
        assert_eq!(buf.underruns, 1);
        assert!(buf.target_frames() > target_before, "an underrun deepens the buffer");
    }

    #[test]
    fn clean_streams_read_near_zero_jitter() {
        // 60 ms sender.
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        run(&mut buf, Instant::now(), 100, Duration::from_millis(60));
        assert!(buf.jitter_us_ewma < 500.0, "60 ms cadence: {} us", buf.jitter_us_ewma);

        // FlowStation sender: one TDMA frame apart, no traffic in frame 18.
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let mut t = Instant::now();
        for i in 0..102 {
            buf.push_at(vec![0; 35], t);
            t += if i % 17 == 16 { FRAME * 2 } else { FRAME };
        }
        assert!(buf.jitter_us_ewma < 500.0, "TDMA cadence: {} us", buf.jitter_us_ewma);
        assert_eq!(buf.target_frames(), BREW_JITTER_BASE_FRAMES);
    }

    #[test]
    fn uneven_arrivals_still_read_as_jitter() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let mut t = Instant::now();
        for i in 0..100 {
            buf.push_at(vec![0; 35], t);
            t += Duration::from_millis(if i % 2 == 0 { 30 } else { 90 });
        }
        assert!(buf.jitter_us_ewma > 20_000.0, "{} us", buf.jitter_us_ewma);
    }

    #[test]
    fn single_dropouts_are_info_repeated_ones_warn() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let mut t = run(&mut buf, Instant::now(), 30, Duration::from_millis(60));
        let mut reports = Vec::new();
        for _ in 0..3 {
            t = drain(&mut buf, t);
            t = run(&mut buf, t + Duration::from_millis(200), 30, Duration::from_millis(60));
            t += BREW_JITTER_WARN_INTERVAL;
            reports.push(buf.health_report(t));
        }
        assert_eq!(buf.underruns, 3);
        assert_eq!(
            reports,
            vec![
                Some(JitterHealth::Dropout),
                Some(JitterHealth::Dropout),
                Some(JitterHealth::RepeatedDropouts)
            ]
        );
    }

    #[test]
    fn reports_are_rate_limited_and_not_repeated() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let t = run(&mut buf, Instant::now(), 30, Duration::from_millis(60));
        let t = drain(&mut buf, t);
        let t = run(&mut buf, t + Duration::from_millis(200), 30, Duration::from_millis(60));
        assert_eq!(buf.health_report(t), Some(JitterHealth::Dropout));
        assert_eq!(buf.health_report(t + Duration::from_secs(1)), None, "rate limit");
        assert_eq!(buf.health_report(t + Duration::from_secs(10)), None, "no new underrun");
    }

    #[test]
    fn elevated_target_warns_as_high_jitter() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let mut t = Instant::now();
        for i in 0..100 {
            buf.push_at(vec![0; 35], t);
            t += Duration::from_millis(if i % 2 == 0 { 0 } else { 240 });
        }
        assert!(buf.target_frames() >= BREW_JITTER_WARN_TARGET_FRAMES, "{}", buf.target_frames());
        assert_eq!(buf.health_report(t), Some(JitterHealth::HighJitter));
    }

    #[test]
    fn warns_only_when_allowed_and_never_for_a_single_dropout() {
        let mut buf = VoiceJitterBuffer::with_initial_latency(0);
        let t = run(&mut buf, Instant::now(), 30, Duration::from_millis(60));
        let t = drain(&mut buf, t);
        run(&mut buf, t + Duration::from_millis(200), 30, Duration::from_millis(60));
        assert!(!buf.maybe_warn_unhealthy(Uuid::nil(), 1, 2, true), "single dropout is info");

        let jittery = || {
            let mut buf = VoiceJitterBuffer::with_initial_latency(0);
            let mut t = Instant::now();
            for i in 0..100 {
                buf.push_at(vec![0; 35], t);
                t += Duration::from_millis(if i % 2 == 0 { 0 } else { 240 });
            }
            buf
        };
        assert!(
            !jittery().maybe_warn_unhealthy(Uuid::nil(), 1, 2, false),
            "talker already warned: info"
        );
        assert!(jittery().maybe_warn_unhealthy(Uuid::nil(), 1, 2, true), "high jitter warns");
    }
}
