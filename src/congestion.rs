//! Rate control from the client's delay feedback, and the resolution/FPS
//! ladder for links too narrow for the negotiated stream (parsec-comparison
//! G6).
//!
//! The client times when the first byte of every video frame arrives against
//! the host's send timestamp. Only differences matter: the lowest value over
//! the last 10-20 s is the path without queues, and anything above it is
//! queueing, at the bottleneck or in the host's own QUIC send buffer (which the
//! host's RTT never sees). Every [`FEEDBACK_INTERVAL`] the client reports the
//! mean queueing delay and the rate it received (`Event::NetworkFeedback`).
//!
//! The host ([`DelayRateController`]) holds the encoder below the received
//! rate when the queue grows (the received rate of an overflowing link is its
//! capacity), probes upwards quickly while far from the last capacity and
//! slowly near it, and [`Ladder`] steps the stream down when even that rate
//! is below what the resolution needs.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How often the client reports delay and received rate.
pub const FEEDBACK_INTERVAL: Duration = Duration::from_millis(100);

/// Two windows, so the minimum always covers 10-20 s of history.
const MIN_WINDOW: Duration = Duration::from_secs(10);

/// Client side: queueing delay of each frame's first byte, and received bytes.
pub struct DelayMeter {
    origin: Instant,
    /// Lowest arrival-minus-send (ms, arbitrary offset) per window.
    min: [Option<i64>; 2],
    window_start: Instant,
    /// Lowest queueing delay this interval: a standing queue delays every
    /// frame, while a burst (a keyframe) or a late wakeup delays only some.
    interval_min: Option<i64>,
    first_frame: Option<Instant>,
    /// (completion, bytes) of the frames received in the last [`RECEIVE_WINDOW`].
    received: VecDeque<(Instant, u64)>,
}

/// The reported rate is over this window: single frames (a keyframe) arrive
/// in bursts, which a 100 ms interval would turn into spikes.
const RECEIVE_WINDOW: Duration = Duration::from_millis(500);

impl DelayMeter {
    pub fn new(now: Instant) -> Self {
        Self {
            origin: now,
            min: [None, None],
            window_start: now,
            interval_min: None,
            first_frame: None,
            received: VecDeque::new(),
        }
    }

    /// A frame whose first byte arrived at `arrived` and its last at
    /// `completed`, sent at `sent` on the host's clock (any fixed offset).
    pub fn frame(&mut self, arrived: Instant, completed: Instant, sent: Duration, bytes: usize) {
        self.received.push_back((completed, bytes as u64));
        if arrived.duration_since(self.window_start) >= MIN_WINDOW {
            self.min = [None, self.min[0]];
            self.window_start = arrived;
        }
        let one_way =
            arrived.duration_since(self.origin).as_millis() as i64 - sent.as_millis() as i64;
        self.min[0] = Some(self.min[0].map_or(one_way, |min| min.min(one_way)));
        let base = self.min.iter().flatten().min().copied().unwrap_or(one_way);
        let delay = one_way - base;
        self.interval_min = Some(self.interval_min.map_or(delay, |min| min.min(delay)));
        self.first_frame.get_or_insert(arrived);
    }

    /// The interval's lowest queueing delay (ms; `None` without frames) and
    /// the rate received over the last [`RECEIVE_WINDOW`] (kbps); starts the
    /// next interval.
    pub fn report(&mut self, now: Instant) -> (Option<u32>, u32) {
        while self
            .received
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > RECEIVE_WINDOW)
        {
            self.received.pop_front();
        }
        let window = now
            .duration_since(self.first_frame.unwrap_or(now))
            .clamp(FEEDBACK_INTERVAL, RECEIVE_WINDOW)
            .as_millis() as u64;
        let bytes: u64 = self.received.iter().map(|(_, bytes)| bytes).sum();
        let kbps = (bytes * 8 / window).min(u64::from(u32::MAX)) as u32;
        let delay = self
            .interval_min
            .take()
            .map(|delay| delay.clamp(0, 60_000) as u32);
        (delay, kbps)
    }
}

/// Queueing delay that counts as the link overflowing (two samples in a row).
const OVERUSE_MS: u32 = 30;
/// Queueing delay under which the rate may grow.
const CLEAR_MS: u32 = 20;
/// Rates are averaged over this window (several frames even at low FPS).
const RATE_WINDOW: Duration = Duration::from_millis(500);
/// The bottleneck estimate averages received rates over busy intervals of
/// this window.
const CAPACITY_WINDOW: Duration = Duration::from_secs(1);
/// Probing stays cautious (~6%/s) near the bottleneck estimate for this long
/// after the last overflow, then fast (~30%/s) again.
const CAPACITY_MEMORY: Duration = Duration::from_secs(5);

/// One feedback interval.
struct Sample {
    at: Instant,
    received: u32,
    encoded: u32,
    /// A queue was building, so the link was busy the whole interval.
    saturated: bool,
}

/// Host side: delay-based rate control (in the spirit of WebRTC's GCC, with
/// BBR-like probing), fed by `Event::NetworkFeedback`.
pub struct DelayRateController {
    started: Instant,
    startup_probe: bool,
    current: u32,
    ceiling: u32,
    floor: u32,
    /// What an overflowing link delivered last: the bottleneck estimate.
    capacity: Option<u32>,
    rates: VecDeque<Sample>,
    over: u32,
    clear_since: Option<Instant>,
    last_decrease: Option<(Instant, u32)>,
    last_increase: Instant,
    /// Until then the queue is our own keyframe draining.
    burst_until: Option<Instant>,
}

impl DelayRateController {
    pub fn new(ceiling: u32, now: Instant) -> Self {
        Self {
            started: now,
            startup_probe: false,
            current: ceiling,
            ceiling,
            floor: ceiling.min(300),
            capacity: None,
            rates: VecDeque::new(),
            over: 0,
            clear_since: None,
            last_decrease: None,
            last_increase: now,
            burst_until: None,
        }
    }

    /// Take over the initial encoder target without jumping to the ceiling.
    pub fn start_at(&mut self, kbps: u32) {
        self.current = kbps.clamp(self.floor, self.ceiling);
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    /// The bottleneck estimate, when the link has overflowed recently.
    pub fn capacity(&self) -> Option<u32> {
        self.capacity
    }

    /// Mean received or encoded rate over the last [`RATE_WINDOW`]; with
    /// `saturated`, received only over intervals with a queue (the link was
    /// busy, so what arrived is what it carries) in the last second.
    fn mean(&self, now: Instant, received: bool, saturated: bool) -> u32 {
        let (sum, count) = self
            .rates
            .iter()
            .filter(|rate| {
                let age = now.duration_since(rate.at);
                if saturated {
                    rate.saturated && age <= CAPACITY_WINDOW
                } else {
                    age <= RATE_WINDOW
                }
            })
            .fold((0_u64, 0_u64), |(sum, count), rate| {
                let value = if received {
                    rate.received
                } else {
                    rate.encoded
                };
                (sum + u64::from(value), count + 1)
            });
        sum.checked_div(count).unwrap_or(0) as u32
    }

    /// Sums of received and encoded rates over the last [`CAPACITY_WINDOW`].
    fn totals(&self, now: Instant) -> (u64, u64) {
        self.rates
            .iter()
            .filter(|rate| now.duration_since(rate.at) <= CAPACITY_WINDOW)
            .fold((0, 0), |(received, encoded), rate| {
                (
                    received + u64::from(rate.received),
                    encoded + u64::from(rate.encoded),
                )
            })
    }

    /// One feedback interval: the client's queueing delay (`None` when no
    /// frame arrived), its received rate, and what the encoder produced
    /// meanwhile. `heavy_loss` (from the host's QUIC counters) counts as
    /// overflow too.
    pub fn observe(
        &mut self,
        now: Instant,
        delay_ms: Option<u32>,
        received_kbps: u32,
        encoded_kbps: u32,
        keyframe_bytes: u64,
        heavy_loss: bool,
    ) -> Option<u32> {
        let delay = delay_ms.unwrap_or(0);
        if keyframe_bytes > 0 {
            // Our own keyframe queues for its size over the link; that is
            // not congestion (and says nothing about capacity).
            let kbps = u64::from(self.capacity.unwrap_or(self.current).max(100));
            let drain = Duration::from_millis(keyframe_bytes * 8 / kbps + 100);
            self.burst_until = Some(now + drain);
        }
        let bursting = self.burst_until.is_some_and(|until| now < until);
        self.rates.push_back(Sample {
            at: now,
            received: received_kbps,
            encoded: encoded_kbps,
            saturated: delay >= OVERUSE_MS && !bursting,
        });
        while self
            .rates
            .front()
            .is_some_and(|rate| now.duration_since(rate.at) > CAPACITY_WINDOW)
        {
            self.rates.pop_front();
        }
        let previous = self.current;
        // A real standing queue or loss ends the fast startup probe.
        if heavy_loss
            || self
                .last_decrease
                .is_some_and(|(at, _)| delay >= OVERUSE_MS && now.duration_since(at) >= RATE_WINDOW)
        {
            self.startup_probe = false;
        }
        self.over = if delay >= OVERUSE_MS || heavy_loss {
            self.over + 1
        } else {
            0
        };
        if bursting && !heavy_loss {
            self.clear_since = None;
        } else if self.over >= 2 || (heavy_loss && self.over >= 1) || delay >= 4 * OVERUSE_MS {
            self.clear_since = None;
            let received = self.mean(now, true, false);
            let encoded = self.mean(now, false, false);
            // More arrives than is produced: the queue is already shrinking.
            let draining = u64::from(received) * 20 > u64::from(encoded) * 21;
            // One cut per queue: the backlog takes a while to drain, so cut
            // again only if it keeps growing, or persists without draining.
            let allowed = self.last_decrease.is_none_or(|(at, at_delay)| {
                let since = now.duration_since(at);
                !draining
                    && ((since >= Duration::from_millis(400) && delay > at_delay + OVERUSE_MS / 2)
                        || since >= Duration::from_millis(1200))
            });
            // Over the last second, less got through than was produced: the
            // link is the limit, and what a busy link delivered is what it
            // carries. A jitter or retransmission spike delays frames too,
            // but they catch up within the second.
            let limited = {
                let (received, encoded) = self.totals(now);
                received * 10 < encoded * 9
            };
            let carried = self.mean(now, true, true);
            let cut = if limited && carried > 0 {
                (self.over >= 2 || delay >= 4 * OVERUSE_MS).then(|| {
                    self.capacity = Some(carried);
                    carried * 85 / 100
                })
            } else {
                // A queue that is not ours (cross traffic) and persists:
                // back off gently.
                (self.over >= 5).then_some(self.current * 9 / 10)
            };
            if let Some(target) = cut.filter(|_| allowed) {
                // Later events never take more than half: a client that stops
                // reading (CPU starved) looks like a very narrow link. The
                // first goes all the way: a session starting far above its
                // link must not build seconds of backlog.
                let limit = if self.last_decrease.is_some() {
                    self.current / 2
                } else {
                    0
                };
                self.current = self.current.min(target.max(limit)).max(self.floor);
                // QUIC startup can briefly queue frames before we have a
                // full throughput window. Still cut immediately, but allow
                // one faster recovery if the queue promptly disappears.
                self.startup_probe = self.last_decrease.is_none()
                    && now.duration_since(self.started) < CAPACITY_WINDOW
                    && !heavy_loss;
                self.last_decrease = Some((now, delay));
            }
        } else if delay_ms.is_some() && delay < CLEAR_MS {
            // (No frame arrived: nothing is known, so the rate holds.)
            let clear_since = *self.clear_since.get_or_insert(now);
            let encoded = self.mean(now, false, false);
            // Roughly two feedback intervals per doubling. Only grow fast
            // before the first cut and with a near-empty queue or light
            // content. The existing recovery probe takes over after a cut.
            if self.last_decrease.is_none()
                && self.current < self.ceiling
                && now.duration_since(self.last_increase) >= Duration::from_millis(175)
                && (delay < 5 || u64::from(encoded) * 2 < u64::from(self.current))
                && !heavy_loss
            {
                self.current = (self.current * 2).min(self.ceiling);
                self.last_increase = now;
            } else if now.duration_since(clear_since) >= Duration::from_millis(300)
                && self
                    .last_decrease
                    .is_none_or(|(at, _)| now.duration_since(at) >= Duration::from_millis(600))
                && now.duration_since(self.last_increase) >= Duration::from_millis(300)
                // Content that does not fill the target says nothing about
                // the link; do not let the target creep up meanwhile.
                && u64::from(encoded) * 10 >= u64::from(self.current) * 6
            {
                let stale = self
                    .last_decrease
                    .is_none_or(|(at, _)| now.duration_since(at) >= CAPACITY_MEMORY);
                if stale
                    || self.capacity.is_some_and(|capacity| {
                        u64::from(self.current) * 4 > u64::from(capacity) * 5
                    })
                {
                    // Well past the old bottleneck, or long without reaching
                    // it: it moved (or was a CPU stall), probe fast again.
                    self.capacity = None;
                }
                let near = self
                    .capacity
                    .is_some_and(|capacity| u64::from(self.current) * 5 >= u64::from(capacity) * 4);
                let step = if self.startup_probe {
                    self.current / 3
                } else if near {
                    (self.current / 50).max(20)
                } else {
                    self.current / 12 + 50
                };
                self.current = (self.current + step).min(self.ceiling);
                if self.current == self.ceiling {
                    self.startup_probe = false;
                }
                self.last_increase = now;
            }
        } else {
            self.clear_since = None;
        }
        (previous != self.current).then_some(self.current)
    }
}

/// Bits per pixel below which a lower resolution looks better than a starved
/// one (H.264; H.265 needs about two thirds). At 30 FPS: 720p 1.4 Mbps,
/// 1080p 3.1 Mbps; at 60 FPS twice that.
const FLOOR_BITS_PER_PIXEL: f64 = 0.05;
/// A lower step must hold this long before stepping down, and the rate must
/// clear the step above by [`STEP_UP_MARGIN`] this long before stepping up.
const STEP_DOWN_AFTER: Duration = Duration::from_secs(4);
const STEP_UP_AFTER: Duration = Duration::from_secs(10);
const STEP_UP_MARGIN: f64 = 1.4;
/// Every step restarts the encoder (a short video gap); never more often.
const MIN_STEP_INTERVAL: Duration = Duration::from_secs(8);

/// Lowest bitrate (kbps) worth streaming `width`x`height` at `fps`.
pub fn floor_kbps(width: u32, height: u32, fps: u32, hevc: bool) -> u32 {
    let codec = if hevc { 2.0 / 3.0 } else { 1.0 };
    (f64::from(width) * f64::from(height) * f64::from(fps) * FLOOR_BITS_PER_PIXEL * codec / 1000.0)
        as u32
}

/// A large initial frame can fill the QUIC send window before the first
/// delay report arrives. Budget about 8 KB per frame, never below the
/// codec's quality floor. Skip the probe unless there is a full doubling
/// of headroom, including for high refresh streams with small frames.
pub fn opening_rate(target: u32, width: u32, height: u32, fps: u32, hevc: bool) -> Option<u32> {
    let opening = floor_kbps(width, height, fps, hevc)
        .max(fps * 64)
        .max(1_500);
    (target >= opening * 2).then_some(opening)
}

/// One rung: stream width and frame rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub width: u32,
    pub fps: u32,
}

/// Give up refresh above 60 Hz before shrinking desktop text. Then try
/// 75% and 50% width, and finally halve the remaining frame rate.
pub struct Ladder {
    steps: Vec<Step>,
    /// Stream cap before sharing the host's bandwidth budget, in kbit/s.
    negotiated_ceiling: u32,
    /// Effective cap after applying the current session's share.
    ceiling: u32,
    /// Source aspect: height = width * aspect.
    aspect: f64,
    hevc: bool,
    level: usize,
    below_since: Option<Instant>,
    above_since: Option<Instant>,
    last_step: Option<Instant>,
}

impl Ladder {
    /// `width`x`height` at `fps` is the negotiated stream.
    pub fn new(width: u32, height: u32, fps: u32, hevc: bool, ceiling: u32) -> Self {
        let mut steps = vec![Step { width, fps }];
        if fps > 60 {
            steps.push(Step { width, fps: 60 });
        }
        let fps = fps.min(60);
        for scale in [3, 2] {
            let scaled = (width * scale / 4) / 8 * 8;
            if scaled >= 320 && scaled < steps.last().unwrap().width {
                steps.push(Step { width: scaled, fps });
            }
        }
        let last = *steps.last().unwrap();
        if fps >= 30 {
            steps.push(Step {
                width: last.width,
                fps: fps / 2,
            });
        }
        Self {
            steps,
            negotiated_ceiling: ceiling,
            ceiling,
            aspect: f64::from(height) / f64::from(width.max(1)),
            hevc,
            level: 0,
            below_since: None,
            above_since: None,
            last_step: None,
        }
    }

    pub fn level(&self) -> usize {
        self.level
    }

    pub fn top(&self) -> Step {
        self.steps[0]
    }

    /// Refresh the per-session bandwidth limit as viewers join or leave.
    /// Only a hard policy limit changes the recovery threshold. A temporary
    /// slowdown on another viewer's connection affects the observed rate.
    pub fn set_policy_ceiling(&mut self, share: Option<u32>) {
        let ceiling = self.negotiated_ceiling.min(share.unwrap_or(u32::MAX));
        if self.ceiling != ceiling {
            self.ceiling = ceiling;
            self.above_since = None;
        }
    }

    fn floor(&self, level: usize) -> u32 {
        let step = self.steps[level];
        let height = (f64::from(step.width) * self.aspect) as u32;
        floor_kbps(step.width, height, step.fps, self.hevc)
    }

    fn recovery_threshold(&self, level: usize) -> f64 {
        let floor = f64::from(self.floor(level));
        // When the effective cap leaves less than 40% headroom, require
        // the full cap for the usual clean interval. Never return to a rung
        // whose floor exceeds the cap: it would immediately start falling.
        (floor * STEP_UP_MARGIN)
            .min(f64::from(self.ceiling))
            .max(floor)
    }

    /// The sustainable rate (kbps) now; returns the rung to switch to.
    pub fn observe(&mut self, now: Instant, kbps: u32) -> Option<Step> {
        let settled = self
            .last_step
            .is_none_or(|at| now.duration_since(at) >= MIN_STEP_INTERVAL);
        if self.level + 1 < self.steps.len() && kbps < self.floor(self.level) {
            self.above_since = None;
            let since = *self.below_since.get_or_insert(now);
            if settled && now.duration_since(since) >= STEP_DOWN_AFTER {
                return Some(self.go(now, self.level + 1));
            }
            return None;
        }
        self.below_since = None;
        if self.level > 0 && f64::from(kbps) >= self.recovery_threshold(self.level - 1) {
            let since = *self.above_since.get_or_insert(now);
            if settled && now.duration_since(since) >= STEP_UP_AFTER {
                return Some(self.go(now, self.level - 1));
            }
        } else {
            self.above_since = None;
        }
        None
    }

    fn go(&mut self, now: Instant, level: usize) -> Step {
        self.level = level;
        self.last_step = Some(now);
        self.below_since = None;
        self.above_since = None;
        self.steps[level]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn meter_reports_delay_above_the_lowest_one_way_time() {
        let start = Instant::now();
        let mut meter = DelayMeter::new(start);
        // Host clock 5 s ahead: only differences matter.
        meter.frame(
            start + 20 * MS,
            start + 20 * MS,
            Duration::from_secs(5),
            1000,
        );
        meter.frame(
            start + 60 * MS,
            start + 60 * MS,
            Duration::from_secs(5) + 30 * MS,
            1000,
        );
        let (delay, kbps) = meter.report(start + 100 * MS);
        assert_eq!(delay, Some(0));
        assert_eq!(kbps, 160);
        assert_eq!(meter.report(start + 200 * MS), (None, 88));
    }

    fn feed(
        rate: &mut DelayRateController,
        start: Instant,
        from: u64,
        to: u64,
        delay: u32,
        received: u32,
        encoded: u32,
    ) {
        for t in (from..to).step_by(100) {
            rate.observe(
                start + MS * t as u32,
                Some(delay),
                received,
                encoded,
                0,
                false,
            );
        }
    }

    #[test]
    fn startup_preserves_small_frames_and_grows_only_on_clear_feedback() {
        assert_eq!(opening_rate(29_859, 1920, 1080, 240, false), None);
        assert_eq!(opening_rate(1_000, 1280, 720, 30, false), None);
        let opening = opening_rate(16_000, 1280, 720, 30, false).unwrap();
        assert_eq!(opening, 1920);
        let now = Instant::now();
        let mut rate = DelayRateController::new(16_000, now);
        rate.start_at(opening);
        rate.observe(now + 200 * MS, None, 0, opening, 0, false);
        assert_eq!(rate.current(), opening);
        rate.observe(now + 300 * MS, Some(1), opening, opening, 0, false);
        assert_eq!(rate.current(), 3840);
        rate.observe(now + 500 * MS, Some(26), opening, 3840, 0, false);
        assert_eq!(rate.current(), 3840);
        feed(&mut rate, now, 600, 1600, 1, 3840, 3840);
        assert_eq!(rate.current(), 16_000);
    }

    #[test]
    fn transient_startup_queue_recovers_before_refresh_downgrade() {
        let start = Instant::now();
        // Replay the original trace with both the old and current host budgets.
        let target = crate::protocol::high_rate_bitrate(8000, 1920, 1080, 240);
        for cap in [29_859, target] {
            let mut rate = DelayRateController::new(cap, start);
            let mut ladder = Ladder::new(1920, 1080, 240, false, cap);
            rate.observe(start + 400 * MS, Some(133), 13_415, cap, 0, false);
            assert_eq!(rate.current(), 11_402);
            for t in (500..5000).step_by(100) {
                let now = start + t * MS;
                let kbps = rate.current();
                rate.observe(now, Some(1), kbps, kbps, 0, false);
                assert_eq!(ladder.observe(now, rate.current()), None);
            }
            assert_eq!(rate.current(), cap);
        }
    }

    #[test]
    fn overflow_cuts_to_what_the_link_delivered_and_probes_back_slowly() {
        let start = Instant::now();
        let mut rate = DelayRateController::new(16_000, start);
        // 16 Mbps into 5: the queue grows; the client receives 5.
        assert_eq!(rate.observe(start, Some(40), 5000, 16_000, 0, false), None);
        // The first cut goes straight to what the link carried.
        assert_eq!(
            rate.observe(start + 100 * MS, Some(60), 5000, 16_000, 0, false),
            Some(4250)
        );
        assert_eq!(rate.capacity(), Some(5000));
        // Later ones take at most half (a stalled client looks like a narrow link).
        let mut later = DelayRateController::new(16_000, start);
        later.last_decrease = Some((start, 0));
        later.observe(start + 1500 * MS, Some(40), 1000, 16_000, 0, false);
        assert_eq!(
            later.observe(start + 1600 * MS, Some(60), 1000, 16_000, 0, false),
            Some(8000)
        );
        feed(&mut rate, start, 200, 600, 60, 5000, 4250);
        // Draining: no further cut while the queue shrinks.
        feed(&mut rate, start, 600, 1000, 50, 5000, 4250);
        assert_eq!(rate.current(), 4250);
        // Clear: grows near the old capacity only by ~2% steps.
        feed(&mut rate, start, 1000, 2000, 2, 4250, 4250);
        assert!(
            rate.current() > 4250 && rate.current() < 4600,
            "{}",
            rate.current()
        );
    }

    #[test]
    fn queue_without_our_overflow_backs_off_gently_and_far_probes_are_fast() {
        let start = Instant::now();
        let mut rate = DelayRateController::new(8000, start);
        feed(&mut rate, start, 0, 500, 40, 8000, 8000);
        assert_eq!(rate.current(), 7200);
        assert_eq!(rate.capacity(), None);
        feed(&mut rate, start, 500, 3000, 0, 7200, 7200);
        assert_eq!(rate.current(), 8000);
    }

    #[test]
    fn idle_content_does_not_raise_the_target() {
        let start = Instant::now();
        let mut rate = DelayRateController::new(8000, start);
        feed(&mut rate, start, 0, 400, 40, 2000, 4000);
        assert_eq!(rate.current(), 1700);
        // Once the busy samples have left the window, nothing grows.
        feed(&mut rate, start, 400, 1000, 0, 200, 200);
        let cut = rate.current();
        feed(&mut rate, start, 1000, 6000, 0, 200, 200);
        assert_eq!(rate.current(), cut);
    }

    #[test]
    fn automatic_bitrate_holds_and_regains_native_video_after_a_dip() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        for (width, height, fps) in [
            (3840, 2160, 60),
            (3840, 2160, 120),
            (3840, 2160, 240),
            (2560, 1440, 120),
            (2560, 1440, 240),
        ] {
            let cap = crate::protocol::auto_bitrate(width, height, fps);
            for hevc in [false, true] {
                let mut ladder = Ladder::new(width, height, fps, hevc, cap);
                assert_eq!(ladder.observe(at(0), cap), None);
                assert_eq!(ladder.observe(at(10), cap), None);
                assert_eq!(ladder.observe(at(11), 1000), None);
                assert!(ladder.observe(at(15), 1000).is_some());
                assert_eq!(ladder.observe(at(16), cap), None);
                assert_eq!(ladder.observe(at(25), cap), None);
                assert_eq!(ladder.observe(at(26), cap), Some(ladder.top()));
            }
        }
    }

    #[test]
    fn policy_share_changes_preserve_the_ladder_and_reset_pending_recovery() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut ladder = Ladder::new(3840, 2160, 60, false, 30_000);
        // Three viewers split 54 Mbps. At 18 Mbps 4K is unsustainable.
        ladder.set_policy_ceiling(Some(18_000));
        assert_eq!(ladder.observe(at(0), 18_000), None);
        assert_eq!(ladder.observe(at(4), 18_000).unwrap().width, 2880);
        assert_eq!(ladder.observe(at(15), 18_000), None);
        // Two viewers can sustain 4K at their new cap, below 30 Mbps.
        for s in 16..26 {
            ladder.set_policy_ceiling(Some(27_000));
            assert_eq!(ladder.observe(at(s), 27_000), None);
        }
        assert_eq!(ladder.observe(at(26), 27_000), Some(ladder.top()));
        // An increased allowance needs its own recovery interval. Neither a
        // larger policy share nor removing the policy can raise the user cap.
        assert_eq!(ladder.observe(at(27), 18_000), None);
        assert_eq!(ladder.observe(at(31), 18_000), None);
        assert!(ladder.observe(at(34), 18_000).is_some());
        assert_eq!(ladder.observe(at(35), 27_000), None);
        ladder.set_policy_ceiling(Some(54_000));
        assert_eq!(ladder.observe(at(45), 30_000), None);
        ladder.set_policy_ceiling(None);
        assert_eq!(ladder.observe(at(55), 30_000), Some(ladder.top()));
    }

    #[test]
    fn a_cap_below_the_native_floor_does_not_cause_repeated_restarts() {
        let start = Instant::now();
        let mut ladder = Ladder::new(3840, 2160, 60, false, 20_000);
        let mut steps = Vec::new();
        for s in 0..60 {
            steps.extend(ladder.observe(start + Duration::from_secs(s), 20_000));
        }
        assert_eq!(
            steps,
            [Step {
                width: 2880,
                fps: 60
            }]
        );
    }

    #[test]
    fn high_refresh_preserves_desktop_detail_before_reducing_width() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut ladder = Ladder::new(2428, 1366, 100, true, 25_819);
        assert_eq!(ladder.observe(at(0), 6126), None);
        assert_eq!(
            ladder.observe(at(4), 6126),
            Some(Step {
                width: 2428,
                fps: 60
            })
        );
        assert_eq!(ladder.observe(at(5), 6126), None);
        assert_eq!(
            ladder.observe(at(12), 6126),
            Some(Step {
                width: 1816,
                fps: 60
            })
        );
        assert_eq!(ladder.observe(at(13), 25819), None);
        assert_eq!(
            ladder.observe(at(23), 25819),
            Some(Step {
                width: 2428,
                fps: 60
            })
        );
        assert_eq!(ladder.observe(at(24), 25819), None);
        assert_eq!(ladder.observe(at(34), 25819), Some(ladder.top()));
        assert_eq!(ladder.level(), 0);
    }

    #[test]
    fn ladder_steps_down_resolution_then_fps_and_back_with_hysteresis() {
        let start = Instant::now();
        let mut ladder = Ladder::new(1280, 720, 30, false, 8000);
        assert_eq!(ladder.floor(0), 1382);
        let at = |s: u64| start + Duration::from_secs(s);
        assert_eq!(ladder.observe(at(0), 1000), None);
        assert_eq!(ladder.observe(at(3), 1000), None);
        assert_eq!(
            ladder.observe(at(4), 1000),
            Some(Step {
                width: 960,
                fps: 30
            })
        );
        // 960 needs ~780 kbps: 1000 holds it.
        for s in 5..30 {
            assert_eq!(ladder.observe(at(s), 1000), None);
        }
        // Up again only well above the 1280 floor, for 10 s.
        assert_eq!(ladder.observe(at(30), 2000), None);
        assert_eq!(
            ladder.observe(at(40), 2000),
            Some(Step {
                width: 1280,
                fps: 30
            })
        );
        // Starved: 75%, 50%, then half rate, each after the minimum interval.
        let mut steps = Vec::new();
        for s in 41..120 {
            steps.extend(ladder.observe(at(s), 100));
        }
        assert_eq!(
            steps,
            [
                Step {
                    width: 960,
                    fps: 30
                },
                Step {
                    width: 640,
                    fps: 30
                },
                Step {
                    width: 640,
                    fps: 15
                }
            ]
        );
        assert_eq!(
            ladder.top(),
            Step {
                width: 1280,
                fps: 30
            }
        );
    }
}
