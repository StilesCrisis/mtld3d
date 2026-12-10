//! One window's pacer, asked about its oldest frame with the window's frames behind it.
//!
//! [`PresentPacer`] reads the frames waiting as a queue and makes every
//! choice for them; this puts it behind the show thread's loop, which takes
//! one frame at a time. The show thread asks about the oldest frame of the
//! device's queue and hands the pacer that frame's window's frames, oldest
//! first, so a frame of another window never counts as newer. When the pacer
//! drops the oldest it is dropped and the show thread asks again; when it
//! presents a frame it is the oldest, shown at the time the pacer names; when
//! it waits, the show thread asks again then, or as soon as the queue changes.
//! The pacer holds no queued frame: each call reads them afresh, so a frame
//! the presenter's claim or a window's leave takes away is simply not there.

use std::collections::VecDeque;

use super::{ClockSchedule, Dropped, Next, PresentPacer, PresentSchedule, WaitingFrames, Watch};
use crate::metal::{command::PRESENT_LOG_TARGET, macdrv::attachment::clock_ring::CLOCK_SLOTS};

/// Frames shown and not yet reported that a pacer keeps a watch for.
const WATCHED: usize = 16;
/// How long after its tick a frame of a clock faster than a fixed display is shown.
///
/// At most a clock period.
/// Room for the copy to finish before the refresh it is meant for; the
/// rate rule keeps the frames a refresh apart, so none waits behind another.
const THINNED_HEADROOM_NS: u64 = 4_000_000;

/// A frame of the window waiting to be shown.
pub struct Waiting {
    pub seq: u64,
    /// The tick its `Present` returned on, in host-clock ns.
    pub tick_ns: u64,
    /// Its clock's period, in ns.
    pub period_ns: u64,
}

/// The display under the window, as the pacer reads it at each call.
#[derive(Clone, Copy, Debug)]
pub struct Display {
    /// Its refresh period at its fastest, in ns (0: unknown).
    pub refresh_ns: u64,
    /// It varies its refresh (`ProMotion`, Adaptive-Sync).
    pub adaptive: bool,
}

/// What happens to the oldest waiting frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Pacing {
    /// Show it at this host time, or at once if that time has passed.
    Show(u64),
    /// Drop it unshown, and ask about the next.
    Discard,
    /// Ask again at this host time, always a later one, or once the queue changes.
    Defer(u64),
}

/// One window's frame pacing on one device.
pub struct WindowPacer {
    pacer: PresentPacer,
    /// Frames shown, by `seq`, until their reports come.
    watches: VecDeque<(u64, Watch)>,
}

/// The window's frames waiting, as [`PresentPacer::next`] reads and drops them.
struct Asked {
    frames: [(u64, ClockSchedule); CLOCK_SLOTS],
    count: usize,
    dropped: bool,
}

impl WaitingFrames for Asked {
    fn count(&self) -> usize {
        self.count
    }

    fn frame(&self, index: usize) -> (u64, ClockSchedule) {
        self.frames[index]
    }

    fn retime(&mut self, index: usize, schedule: ClockSchedule) {
        self.frames[index].1 = schedule;
    }

    fn drop_frame(&mut self, index: usize, _why: Dropped) {
        // The pacer drops only the oldest, and the show thread asks again
        // once it is gone: the call ends with the first drop.
        if index == 0 {
            self.dropped = true;
            self.count = 0;
        }
    }
}

impl WindowPacer {
    /// A pacer that has seen no frame.
    pub fn new() -> Self {
        Self {
            pacer: PresentPacer::new(),
            watches: VecDeque::with_capacity(WATCHED),
        }
    }

    /// What to do with `frames[0]`, the window's oldest waiting frame, at `now_ns`.
    ///
    /// `frames` are the window's frames waiting, oldest first; past the
    /// ring's slots, the newest are not read.
    pub fn schedule(&mut self, frames: &[Waiting], display: Display, now_ns: u64) -> Pacing {
        let Some(oldest) = frames.first() else {
            return Pacing::Defer(now_ns.saturating_add(1));
        };
        let (refresh_ns, adaptive) = (display.refresh_ns, display.adaptive);
        // Faster than a fixed display, the rate rule already left a frame
        // a refresh: no backlog builds, so each is shown in order a short
        // headroom after its tick, and the display's queue fills every
        // refresh.
        if !adaptive && oldest.period_ns < refresh_ns {
            let headroom = THINNED_HEADROOM_NS.min(oldest.period_ns);
            return Pacing::Show(oldest.tick_ns.saturating_add(headroom));
        }
        let mut asked = Asked {
            frames: [(0, ClockSchedule::NONE); CLOCK_SLOTS],
            count: frames.len().min(CLOCK_SLOTS),
            dropped: false,
        };
        for (slot, frame) in asked.frames.iter_mut().zip(frames) {
            *slot = (
                frame.seq,
                ClockSchedule::for_frame(&PresentSchedule {
                    tick_ns: frame.tick_ns,
                    presented_ns: 0,
                    period_ns: frame.period_ns,
                    queue_frames: 1,
                }),
            );
        }
        let next = self.pacer.next(&mut asked, now_ns, refresh_ns, adaptive);
        self.log_events();
        if asked.dropped {
            return Pacing::Discard;
        }
        match next {
            Next::Present(present) => {
                let at_ns = present.schedule.at_ns;
                if let Some(watch) = self.pacer.committed(&present, now_ns) {
                    if self.watches.len() == WATCHED {
                        self.watches.pop_front();
                    }
                    self.watches.push_back((oldest.seq, watch));
                }
                Pacing::Show(at_ns)
            }
            Next::Wait { until_ns } => Pacing::Defer(until_ns),
            Next::Idle => Pacing::Defer(now_ns.saturating_add(1)),
        }
    }

    /// The frame `seq`, committed at `committed_ns`, reached the screen at `shown_ns` (0: never).
    ///
    /// A frame committed late for its time, after a wait for a drawable,
    /// says nothing about the display's latency.
    pub fn report(&mut self, seq: u64, shown_ns: u64, committed_ns: u64) {
        while self
            .watches
            .front()
            .is_some_and(|&(watched, _)| watched < seq)
        {
            self.watches.pop_front();
        }
        if self
            .watches
            .front()
            .is_some_and(|&(watched, _)| watched == seq)
            && let Some((_, watch)) = self.watches.pop_front()
        {
            self.pacer.shown(&watch, shown_ns, committed_ns);
            self.log_events();
        }
    }

    /// Log the pacer's events: how it follows the display, for a pacing trace.
    fn log_events(&mut self) {
        for event in self.pacer.take_events() {
            log::debug!(target: PRESENT_LOG_TARGET, "pacer: {event}");
        }
    }
}

#[cfg(test)]
mod tests;
