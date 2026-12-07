//! The headroom of a present clock: how long after its tick a frame is shown.
//!
//! A clocked frame is shown at its tick plus a headroom, room for its GPU
//! work, so the refresh that shows it follows from the tick alone. Too
//! little and frames finish after their time, so the display drops or holds
//! them; too much only adds latency. How much a frame needs depends on the
//! machine and the game, so unless `present.clock` pins a value the
//! presenter learns it from how long after their ticks frames finish.
//!
//! The governor starts at [`MIN_HEADROOM_NS`] and moves on two speeds. A
//! frame is late when its GPU work finished after its time although its
//! `Present` came on its tick. What the load needs is the finish-after-tick
//! of the [`NEED_RANK`]th slowest counted frame of the last
//! [`NEED_WINDOW_NS`], plus [`NEED_MARGIN_NS`]: every frame but the slowest
//! few would have been on time. Once [`LATE_TRIGGER`] of the last
//! [`LATE_WINDOW`] counted frames were late, the headroom rises in one step
//! to that need. Otherwise it drifts down by [`DRIFT_NS_PER_MIN`] a minute,
//! never below the need and never below the minimum, and holds while no
//! frame of the window was counted, which says nothing of the load. A steady load
//! therefore settles where fewer than [`NEED_RANK`] frames of the window
//! would be late, which is rarer than [`LATE_TRIGGER`] in [`LATE_WINDOW`],
//! so it stays there rather than rising and falling, and a load that
//! lightens gives the latency back over seconds. It never exceeds the
//! clock's queue, `queue frames` periods, where a frame would be shown after
//! the next ones.
//!
//! The GPU runs a clock's frames one after another, so one slow frame makes
//! the queue's worth of frames behind it late as well: a late frame within
//! the queue after another late one belongs to its run, and a run counts
//! once towards a rise. Its frames still count towards the need.
//!
//! Some frames say nothing about the load and are not counted: one whose
//! `Present` came after its tick (the game was late, not the GPU), one that
//! waited on a known stall (a blocking flush or upload wait, a shader or
//! pipeline build) and the queue's worth of frames after it, which inherit
//! the backlog, the queue's worth of frames after a rise, which were
//! scheduled at the headroom before it, and one later than the cap, whose
//! lateness no headroom would absorb.

use std::collections::VecDeque;

use mtld3d_shared::frame_metadata::{PresentSchedule, ScheduleFlags};

/// Nanoseconds in a second.
const NS_PER_SEC: u64 = 1_000_000_000;

/// The headroom a clock starts at, and the least it drifts down to: 1 ms.
pub const MIN_HEADROOM_NS: u64 = 1_000_000;

/// How far back the need counts frames, in nanoseconds of their finish times: 2 s.
pub const NEED_WINDOW_NS: u64 = 2 * NS_PER_SEC;

/// What the need adds to the finish-after-tick of the frame it is set by: 0.25 ms.
pub const NEED_MARGIN_NS: u64 = 250_000;

/// The frame of the window that sets the need, counted from the slowest: the third.
///
/// One fewer than [`LATE_TRIGGER`], so a load at its need leaves too few
/// late frames to raise the headroom again.
pub const NEED_RANK: usize = 3;

/// The counted frames whose lateness decides a rise.
pub const LATE_WINDOW: usize = 60;

/// Late frames among the last [`LATE_WINDOW`] counted that raise the headroom to the need.
pub const LATE_TRIGGER: usize = 3;

/// How fast the headroom drifts down, in nanoseconds a minute: 1 ms.
pub const DRIFT_NS_PER_MIN: u64 = 1_000_000;

/// Host nanoseconds over which the headroom drifts down by one nanosecond.
const NS_PER_DRIFT_NS: u64 = 60 * NS_PER_SEC / DRIFT_NS_PER_MIN;

/// A rise of the headroom, for the log.
#[derive(Debug, PartialEq, Eq)]
pub struct Raise {
    /// The headroom before, in nanoseconds.
    pub from_ns: u64,
    /// The headroom after, in nanoseconds.
    pub to_ns: u64,
    /// Late frames among the counted ones that decided it.
    pub late: usize,
    /// The counted frames those were among.
    pub window: usize,
    /// The finish-after-tick of the frame that set the need, in nanoseconds.
    pub slowest_ns: u64,
}

/// Where a drifting headroom stands, for the log.
#[derive(Debug, PartialEq, Eq)]
pub struct Drift {
    /// The headroom now, in nanoseconds.
    pub headroom_ns: u64,
    /// What the load needs ([`HeadroomGovernor::needed_ns`]); 0 when nothing was counted.
    pub needed_ns: u64,
}

/// One clocked frame whose GPU work has finished.
#[derive(Debug)]
pub struct Finished {
    /// The tick the frame's `Present` returned on.
    pub tick_ns: u64,
    /// When the game called `Present`.
    pub presented_ns: u64,
    /// The time the frame was to be shown.
    pub at_ns: u64,
    /// When the frame's GPU work finished.
    pub finish_ns: u64,
    /// The cap on the headroom when the frame was scheduled ([`cap_ns`]).
    pub cap_ns: u64,
    /// The frames after a stall the governor leaves out with it: the clock's queue.
    pub queue_frames: u32,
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

/// The headroom of the frame `wire` describes at `now_ns`: the one it pins, or the governor's.
///
/// A frame that starts a new clock starts the governor over first. A pinned
/// headroom leaves the governor alone.
pub fn headroom_for(governor: &mut HeadroomGovernor, wire: &PresentSchedule, now_ns: u64) -> u64 {
    if wire.headroom_ns != 0 {
        return wire.headroom_ns;
    }
    if wire.flags.contains(ScheduleFlags::RESTART) {
        governor.reset();
    }
    governor.headroom(now_ns, cap_ns(wire.period_ns, wire.queue_frames))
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
    headroom_ns: u64,
    /// Counted frames' finish time and finish-after-tick, oldest first, within [`NEED_WINDOW_NS`].
    needs: VecDeque<(u64, u64)>,
    /// Whether each of the last [`LATE_WINDOW`] counted frames started a run of late frames.
    ///
    /// Oldest first.
    late: VecDeque<bool>,
    /// Frames of the current run of late frames still to come; 0 outside a run.
    run_left: u32,
    /// Frames still to leave out after a stall or a rise.
    excluded: u32,
    /// The host time the drift has been applied up to; `None` before the first use.
    drifted_to: Option<u64>,
    /// Whether the drift has moved the headroom since it was last reported.
    drift_unreported: bool,
    /// When the drift was last reported; `None` before the first report.
    drift_reported_at: Option<u64>,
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
            needs: VecDeque::new(),
            late: VecDeque::with_capacity(LATE_WINDOW),
            run_left: 0,
            excluded: 0,
            drifted_to: None,
            drift_unreported: false,
            drift_reported_at: None,
        }
    }

    /// Start over, as a new clock does.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// The headroom at `now_ns` for a frame whose clock caps it at `cap_ns`.
    pub fn headroom(&mut self, now_ns: u64, cap_ns: u64) -> u64 {
        self.drift(now_ns);
        self.headroom_ns.min(cap_ns).max(1)
    }

    /// What the load needs: the [`NEED_RANK`]th slowest finish-after-tick plus the margin.
    ///
    /// The slowest, while the window holds fewer frames than that. `None`
    /// before any frame was counted in the window.
    #[must_use]
    pub fn needed_ns(&self) -> Option<u64> {
        self.slowest_ns().map(|slowest| slowest + NEED_MARGIN_NS)
    }

    /// The finish-after-tick of the frame that sets the need.
    fn slowest_ns(&self) -> Option<u64> {
        let mut needs: Vec<u64> = self.needs.iter().map(|&(_, need)| need).collect();
        needs.sort_unstable_by(|a, b| b.cmp(a));
        let rank = NEED_RANK.min(needs.len());
        rank.checked_sub(1).map(|index| needs[index])
    }

    /// Learn from a frame whose GPU work finished; the rise it caused, if any.
    pub fn observe(&mut self, frame: &Finished) -> Option<Raise> {
        self.drift(frame.finish_ns);
        if frame.stalled {
            self.excluded = frame.queue_frames;
            return None;
        }
        if self.excluded > 0 {
            self.excluded -= 1;
            return None;
        }
        if frame.presented_ns > frame.tick_ns {
            return None;
        }
        let need = frame.finish_ns.saturating_sub(frame.tick_ns);
        if need > frame.cap_ns {
            return None;
        }
        self.needs.push_back((frame.finish_ns, need));
        self.expire(frame.finish_ns);
        if self.late.len() == LATE_WINDOW {
            self.late.pop_front();
        }
        let starts_run = if frame.finish_ns <= frame.at_ns {
            self.run_left = 0;
            false
        } else if self.run_left > 0 {
            self.run_left -= 1;
            false
        } else {
            self.run_left = frame.queue_frames;
            true
        };
        self.late.push_back(starts_run);
        let late_count = self.late.iter().filter(|&&late| late).count();
        if late_count < LATE_TRIGGER {
            return None;
        }
        let slowest_ns = self.slowest_ns().unwrap_or(need);
        let from_ns = self.headroom_ns;
        self.headroom_ns = from_ns.max((slowest_ns + NEED_MARGIN_NS).min(frame.cap_ns));
        let window = self.late.len();
        self.late.clear();
        self.run_left = 0;
        self.excluded = frame.queue_frames;
        Some(Raise {
            from_ns,
            to_ns: self.headroom_ns,
            late: late_count,
            window,
            slowest_ns,
        })
    }

    /// Where the headroom stands, once a second at most while the drift is moving it.
    pub fn drift_report(&mut self, now_ns: u64) -> Option<Drift> {
        if !self.drift_unreported
            || self
                .drift_reported_at
                .is_some_and(|at| now_ns.saturating_sub(at) < NS_PER_SEC)
        {
            return None;
        }
        self.drift_unreported = false;
        self.drift_reported_at = Some(now_ns);
        Some(Drift {
            headroom_ns: self.headroom_ns,
            needed_ns: self.needed_ns().unwrap_or(0),
        })
    }

    /// Drop the needs older than the window before `now_ns`.
    fn expire(&mut self, now_ns: u64) {
        while self
            .needs
            .front()
            .is_some_and(|&(finished, _)| now_ns.saturating_sub(finished) > NEED_WINDOW_NS)
        {
            self.needs.pop_front();
        }
    }

    /// Lower the headroom by the drift since the last call, to no less than the need or minimum.
    ///
    /// Time with no counted frame in the window passes without lowering it.
    fn drift(&mut self, now_ns: u64) {
        let Some(from) = self.drifted_to else {
            self.drifted_to = Some(now_ns);
            return;
        };
        if now_ns <= from {
            return;
        }
        self.expire(now_ns);
        let steps = (now_ns - from) / NS_PER_DRIFT_NS;
        self.drifted_to = Some(from + steps * NS_PER_DRIFT_NS);
        let Some(need) = self.needed_ns() else {
            return;
        };
        let floor = need.max(MIN_HEADROOM_NS);
        if self.headroom_ns > floor && steps > 0 {
            self.headroom_ns = self.headroom_ns.saturating_sub(steps).max(floor);
            self.drift_unreported = true;
        }
    }
}

#[cfg(test)]
mod tests;
