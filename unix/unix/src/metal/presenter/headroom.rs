//! The headroom of a present clock: how long after its tick a frame is shown.
//!
//! A clocked frame is shown at its tick plus a headroom, room for its GPU
//! work, so the refresh that shows it follows from the tick alone. Too
//! little and frames finish after their time, so the display drops or holds
//! them; too much only adds latency. How much a frame needs depends on the
//! machine and the game, so the presenter learns it from how long after
//! their ticks frames finish.
//!
//! The headroom is the [`NEED_PERCENTILE`]th percentile of every counted
//! frame's finish-after-tick since the clock started, plus
//! [`NEED_MARGIN_NS`], no less than [`MIN_HEADROOM_NS`] and no more than the
//! clock's queue, `queue frames` periods, where a frame would be shown after
//! the next ones. It starts at the minimum. Counting every frame of the
//! clock, rather than a recent window, lets it settle: the longer a game
//! runs, the less one scene moves it, so the latency on screen stays where
//! it is through a song or a level rather than stepping when the load
//! changes, and a game's own timing offset can absorb a latency that holds.
//!
//! Some frames say nothing about the load and are not counted: one whose
//! `Present` came after its tick (the game was late, not the GPU), one that
//! waited on a known stall (a blocking flush or upload wait, a shader or
//! pipeline build), and one later than the cap, whose lateness no headroom
//! would absorb.

use mtld3d_shared::frame_metadata::{PresentSchedule, ScheduleFlags};

/// Nanoseconds in a second.
const NS_PER_SEC: u64 = 1_000_000_000;

/// The headroom a clock starts at, and the least it takes: 1 ms.
pub const MIN_HEADROOM_NS: u64 = 1_000_000;

/// The percentile of the counted frames' finish-after-tick the headroom covers.
///
/// High enough that the latency settles above all but the rarest frames,
/// low enough that a handful of outliers, which no headroom short of the
/// cap would cover, do not set it.
pub const NEED_PERCENTILE: u64 = 99;

/// What the headroom adds to the percentile: 0.25 ms.
pub const NEED_MARGIN_NS: u64 = 250_000;

/// The width of one bucket of the finish-after-tick histogram: 10 µs.
const BUCKET_NS: u64 = 10_000;

/// Buckets in the histogram, covering 100 ms; a slower frame counts in the last.
const BUCKETS: usize = 10_000;

/// How far the headroom moves before the log reports it again: 0.1 ms.
const REPORT_STEP_NS: u64 = 100_000;

/// Where the headroom stands, for the log.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// The headroom now, in nanoseconds, before the cap.
    pub headroom_ns: u64,
    /// The frames counted since the clock started.
    pub frames: u64,
}

/// One clocked frame whose GPU work has finished.
#[derive(Debug)]
pub struct Finished {
    /// The tick the frame's `Present` returned on.
    pub tick_ns: u64,
    /// When the game called `Present`.
    pub presented_ns: u64,
    /// When the frame's GPU work finished.
    pub finish_ns: u64,
    /// The cap on the headroom when the frame was scheduled ([`cap_ns`]).
    pub cap_ns: u64,
    /// Whether the frame waited on a known stall.
    pub stalled: bool,
}

/// The most headroom a clock of `period_ns` queueing `queue_frames` frames takes.
#[must_use]
pub const fn cap_ns(period_ns: u64, queue_frames: u32) -> u64 {
    let frames = if queue_frames == 0 {
        1
    } else {
        queue_frames as u64
    };
    period_ns.saturating_mul(frames)
}

/// The governor's headroom for the frame `wire` describes.
///
/// A frame that starts a new clock starts the governor over first.
pub fn headroom_for(governor: &mut HeadroomGovernor, wire: &PresentSchedule) -> u64 {
    if wire.flags.contains(ScheduleFlags::RESTART) {
        governor.reset();
    }
    governor.headroom(cap_ns(wire.period_ns, wire.queue_frames))
}

/// When the frame `wire` describes is shown, `headroom_ns` after its tick.
///
/// Or that long after its `Present`, when that came later than the tick
/// plus the headroom: a time already past would leave the frame overdue
/// before its GPU work is done.
#[must_use]
pub const fn shown_at(wire: &PresentSchedule, headroom_ns: u64) -> u64 {
    let on_tick = wire.tick_ns + headroom_ns;
    if on_tick > wire.presented_ns {
        on_tick
    } else {
        wire.presented_ns + headroom_ns
    }
}

/// The learned headroom of one device's present clock.
#[derive(Debug)]
pub struct HeadroomGovernor {
    /// The headroom before the cap: the percentile plus the margin, or the minimum.
    headroom_ns: u64,
    /// Counted frames by finish-after-tick, [`BUCKET_NS`] a bucket.
    histogram: Box<[u32]>,
    /// The frames counted since the clock started.
    frames: u64,
    /// The headroom last reported and when; `None` before the first report.
    reported: Option<(u64, u64)>,
}

impl Default for HeadroomGovernor {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadroomGovernor {
    /// A governor at [`MIN_HEADROOM_NS`] that has seen no frame.
    #[must_use]
    pub fn new() -> Self {
        Self {
            headroom_ns: MIN_HEADROOM_NS,
            histogram: vec![0; BUCKETS].into_boxed_slice(),
            frames: 0,
            reported: None,
        }
    }

    /// Start over, as a new clock does.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// The headroom for a frame whose clock caps it at `cap_ns`.
    #[must_use]
    pub fn headroom(&self, cap_ns: u64) -> u64 {
        self.headroom_ns.min(cap_ns).max(1)
    }

    /// Learn from a frame whose GPU work finished.
    pub fn observe(&mut self, frame: &Finished) {
        if frame.stalled || frame.presented_ns > frame.tick_ns {
            return;
        }
        let need = frame.finish_ns.saturating_sub(frame.tick_ns);
        if need > frame.cap_ns {
            return;
        }
        let bucket =
            usize::try_from(need / BUCKET_NS).map_or(BUCKETS - 1, |bucket| bucket.min(BUCKETS - 1));
        self.histogram[bucket] = self.histogram[bucket].saturating_add(1);
        self.frames += 1;
        self.headroom_ns = (self.percentile_ns() + NEED_MARGIN_NS).max(MIN_HEADROOM_NS);
    }

    /// The finish-after-tick [`NEED_PERCENTILE`] of the counted frames are at or under.
    ///
    /// The top of the bucket it falls in, so it covers every frame of that bucket.
    fn percentile_ns(&self) -> u64 {
        let want = (self.frames * NEED_PERCENTILE).div_ceil(100).max(1);
        let mut seen = 0;
        let mut top_ns = 0;
        for (bucket, &count) in (1..).zip(self.histogram.iter()) {
            seen += u64::from(count);
            top_ns = bucket * BUCKET_NS;
            if seen >= want {
                break;
            }
        }
        top_ns
    }

    /// Where the headroom stands, when it moved [`REPORT_STEP_NS`] since the last report.
    ///
    /// Once a second at most; the first is reported at once.
    pub const fn report(&mut self, now_ns: u64) -> Option<Report> {
        if let Some((reported_ns, reported_at)) = self.reported
            && (reported_ns.abs_diff(self.headroom_ns) < REPORT_STEP_NS
                || now_ns.saturating_sub(reported_at) < NS_PER_SEC)
        {
            return None;
        }
        self.reported = Some((self.headroom_ns, now_ns));
        Some(Report {
            headroom_ns: self.headroom_ns,
            frames: self.frames,
        })
    }
}

#[cfg(test)]
mod tests;
