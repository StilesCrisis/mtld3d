//! The headroom governor against synthetic loads on a fake 120 Hz clock.
//!
//! Each frame's `Present` comes on its tick and finishes a given time after
//! it; the governor then sees it finish. Times are host nanoseconds from an
//! arbitrary start.

use super::*;

const MS: u64 = 1_000_000;

/// A 120 Hz period.
const PERIOD_NS: u64 = 8_333_333;

const QUEUE_FRAMES: u32 = 3;

/// Frames a second at 120 Hz.
const PER_SEC: u64 = 120;

/// A fake clock driving one governor a frame a period.
struct Run {
    governor: HeadroomGovernor,
    tick_ns: u64,
}

impl Run {
    fn new() -> Self {
        Self {
            governor: HeadroomGovernor::new(),
            tick_ns: 1_000 * MS,
        }
    }

    /// One frame whose `Present` came at `presented_ns` and that finishes `need_ns` after its tick.
    fn frame_presented(&mut self, need_ns: u64, stalled: bool, presented_ns: u64) {
        self.governor.observe(&Finished {
            tick_ns: self.tick_ns,
            presented_ns,
            finish_ns: self.tick_ns + need_ns,
            cap_ns: cap_ns(PERIOD_NS, QUEUE_FRAMES),
            stalled,
        });
        self.tick_ns += PERIOD_NS;
    }

    /// `frames` frames on their ticks; the headroom after each.
    ///
    /// Each needs a time from `need_ns`, varied by up to `jitter_ns` either way.
    fn frames(&mut self, frames: u64, need_ns: u64, jitter_ns: u64) -> Vec<u64> {
        (0..frames)
            .map(|i| {
                // A fixed pattern spread over the jitter, so the run is repeatable.
                let spread = (i * 7_919) % (2 * jitter_ns + 1);
                let tick = self.tick_ns;
                self.frame_presented(need_ns - jitter_ns + spread, false, tick);
                self.headroom()
            })
            .collect()
    }

    fn headroom(&self) -> u64 {
        self.governor.headroom(cap_ns(PERIOD_NS, QUEUE_FRAMES))
    }
}

/// The headroom that covers frames needing `need_ns`.
///
/// The top of its histogram bucket plus the margin.
const fn covering(need_ns: u64) -> u64 {
    (need_ns / BUCKET_NS + 1) * BUCKET_NS + NEED_MARGIN_NS
}

#[test]
fn a_new_clock_starts_at_the_minimum() {
    assert_eq!(Run::new().headroom(), MIN_HEADROOM_NS);
}

/// A steady load settles just above all but its slowest percent of frames and stays there.
#[test]
fn a_steady_load_settles_at_its_percentile_and_stays() {
    let mut run = Run::new();
    // Frames finish 2.5 to 3.5 ms after their ticks.
    let headrooms = run.frames(120 * PER_SEC, 3 * MS, MS / 2);
    let settled = *headrooms.last().expect("frames ran");
    assert!(
        (covering(3_480_000)..=covering(3_500_000)).contains(&settled),
        "settled at {settled} ns, just above the 99th percentile of 2.5 to 3.5 ms"
    );
    let after = &headrooms[usize::try_from(10 * PER_SEC).expect("small")..];
    let (low, high) = (
        after.iter().min().expect("frames ran"),
        after.iter().max().expect("frames ran"),
    );
    assert!(high - low <= 20_000, "moved {} ns once settled", high - low);
}

/// A load heavier than the clock has seen for more than a percent of its frames raises it.
#[test]
fn a_heavier_load_raises_the_headroom() {
    let mut run = Run::new();
    run.frames(10 * PER_SEC, MS / 2, 0);
    assert_eq!(
        run.headroom(),
        MIN_HEADROOM_NS,
        "a light load needs no more"
    );
    run.frames(10 * PER_SEC, 5 * MS, 0);
    assert_eq!(run.headroom(), covering(5 * MS));
}

/// A few slow frames among many, as a new scene's first frames, do not move a settled headroom.
#[test]
fn a_burst_of_slow_frames_does_not_move_a_settled_headroom() {
    let mut run = Run::new();
    run.frames(60 * PER_SEC, 2 * MS, 0);
    let settled = run.headroom();
    assert_eq!(settled, covering(2 * MS));
    run.frames(PER_SEC / 4, 8 * MS, 0);
    run.frames(10 * PER_SEC, 2 * MS, 0);
    assert_eq!(run.headroom(), settled);
}

/// A lighter scene after a heavier one keeps the latency the clock settled at.
#[test]
fn a_lighter_load_does_not_lower_the_headroom_mid_run() {
    let mut run = Run::new();
    run.frames(60 * PER_SEC, 4 * MS, 0);
    let settled = run.headroom();
    run.frames(60 * PER_SEC, MS, 0);
    assert_eq!(run.headroom(), settled);
}

/// Stalled frames, late `Present`s and frames past the cap say nothing of the load.
#[test]
fn stalls_late_presents_and_frames_past_the_cap_are_not_counted() {
    let mut run = Run::new();
    run.frames(PER_SEC, MS / 2, 0);
    for _ in 0..PER_SEC {
        run.frame_presented(20 * MS, true, run.tick_ns);
        run.frame_presented(9 * MS, false, run.tick_ns + 6 * MS);
        run.frame_presented(cap_ns(PERIOD_NS, QUEUE_FRAMES) + MS, false, run.tick_ns);
    }
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// The headroom never passes the clock's queue of periods.
#[test]
fn the_headroom_is_capped_at_the_queue() {
    let mut run = Run::new();
    let cap = cap_ns(PERIOD_NS, QUEUE_FRAMES);
    run.frames(PER_SEC, cap - MS / 10, 0);
    assert_eq!(run.headroom(), cap);
    assert_eq!(
        cap_ns(PERIOD_NS, 0),
        PERIOD_NS,
        "an empty queue still holds a frame"
    );
}

/// The headroom is reported at once, then when it moves.
///
/// A tenth of a millisecond, once a second at most.
#[test]
fn the_headroom_is_reported_when_it_moves() {
    let mut run = Run::new();
    run.frames(1, 2 * MS, 0);
    let first = run
        .governor
        .report(run.tick_ns)
        .expect("the first is reported");
    assert_eq!(
        first,
        Report {
            headroom_ns: covering(2 * MS),
            frames: 1
        }
    );
    run.frames(2 * PER_SEC, 2 * MS, 0);
    assert_eq!(run.governor.report(run.tick_ns), None, "it has not moved");
    run.frames(PER_SEC / 2, 3 * MS, 0);
    let moved_at = run.tick_ns;
    let moved = run
        .governor
        .report(moved_at)
        .expect("moved, and seconds passed");
    assert_eq!(moved.headroom_ns, covering(3 * MS));
    run.frames(PER_SEC / 2, 5 * MS, 0);
    assert_eq!(
        run.governor.report(run.tick_ns),
        None,
        "a second has not passed"
    );
    run.frames(PER_SEC / 2 + 1, 5 * MS, 0);
    assert!(run.tick_ns - moved_at >= NS_PER_SEC);
    let later = run
        .governor
        .report(run.tick_ns)
        .expect("moved, and a second passed");
    assert_eq!(later.headroom_ns, covering(5 * MS));
}

/// A reset starts over at the minimum, as a new clock after `Reset` does.
#[test]
fn a_reset_starts_over() {
    let mut run = Run::new();
    run.frames(PER_SEC, 5 * MS, 0);
    assert!(run.headroom() > MIN_HEADROOM_NS);
    run.governor.reset();
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// A clocked frame of the fake clock at `tick_ns`.
const fn wire(tick_ns: u64, flags: ScheduleFlags) -> PresentSchedule {
    PresentSchedule {
        tick_ns,
        presented_ns: tick_ns,
        period_ns: PERIOD_NS,
        queue_frames: QUEUE_FRAMES,
        flags,
    }
}

/// A frame that starts a new clock starts the governor over; any other keeps what it learned.
#[test]
fn a_new_clock_starts_the_governor_over() {
    let mut run = Run::new();
    run.frames(PER_SEC, 5 * MS, 0);
    let learned = run.headroom();
    assert!(learned > 5 * MS);
    let tick = run.tick_ns;
    assert_eq!(
        headroom_for(&mut run.governor, &wire(tick, ScheduleFlags::empty())),
        learned
    );
    assert_eq!(
        headroom_for(&mut run.governor, &wire(tick, ScheduleFlags::RESTART)),
        MIN_HEADROOM_NS,
        "a new clock starts over"
    );
}

/// A `Present` later than its tick plus the headroom is shown that long after it came.
#[test]
fn a_late_present_is_shown_a_headroom_after_it_came() {
    let mut late = wire(100 * MS, ScheduleFlags::empty());
    late.presented_ns = 103 * MS;
    assert_eq!(shown_at(&late, 2 * MS), 105 * MS);
    assert_eq!(shown_at(&late, 4 * MS), 104 * MS, "still on its tick");
}
