//! The headroom governor against synthetic loads on a fake 120 Hz clock.
//!
//! Each frame's `Present` comes on its tick, is scheduled at the tick plus
//! the governor's headroom, and finishes a given time after the tick; the
//! governor then sees it finish. Times are host nanoseconds from an
//! arbitrary start.

use super::*;

const MS: u64 = 1_000_000;

/// A 120 Hz period.
const PERIOD_NS: u64 = 8_333_333;

const QUEUE_FRAMES: u32 = 3;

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

    /// One frame on its tick that finishes `need_ns` after it; the headroom it was given.
    fn frame(&mut self, need_ns: u64, stalled: bool) -> u64 {
        self.frame_presented(need_ns, stalled, self.tick_ns)
    }

    /// One frame whose `Present` came at `presented_ns`.
    fn frame_presented(&mut self, need_ns: u64, stalled: bool, presented_ns: u64) -> u64 {
        let cap = cap_ns(PERIOD_NS, QUEUE_FRAMES);
        let headroom = self.governor.headroom(self.tick_ns, cap);
        let _ = self.governor.observe(&Finished {
            tick_ns: self.tick_ns,
            presented_ns,
            at_ns: self.tick_ns + headroom,
            finish_ns: self.tick_ns + need_ns,
            cap_ns: cap,
            queue_frames: QUEUE_FRAMES,
            stalled,
        });
        self.tick_ns += PERIOD_NS;
        headroom
    }

    /// `frames` frames each needing a time from `need_ns`, varied by up to `jitter_ns` either way.
    fn frames(&mut self, frames: u64, need_ns: u64, jitter_ns: u64) -> Vec<u64> {
        (0..frames)
            .map(|i| {
                // A fixed pattern spread over the jitter, so the run is repeatable.
                let spread = (i * 7_919) % (2 * jitter_ns + 1);
                self.frame(need_ns - jitter_ns + spread, false)
            })
            .collect()
    }

    fn headroom(&mut self) -> u64 {
        self.governor
            .headroom(self.tick_ns, cap_ns(PERIOD_NS, QUEUE_FRAMES))
    }
}

/// Frames a second at 120 Hz.
const PER_SEC: u64 = 120;

#[test]
fn a_new_clock_starts_at_the_minimum() {
    let mut run = Run::new();
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// A steady load settles just above what it needs and stays there: no sawtooth.
#[test]
fn a_steady_load_settles_just_above_its_need_and_stays() {
    let mut run = Run::new();
    // Frames finish 2.5 to 3.5 ms after their ticks.
    let headrooms = run.frames(60 * PER_SEC, 3 * MS, MS / 2);
    let settled = *headrooms.last().expect("frames ran");
    assert!(
        (3_500_000..=3_500_000 + NEED_MARGIN_NS + 1).contains(&settled),
        "settled at {settled} ns, just above the 3.5 ms the slowest frame needs"
    );
    // After the first seconds, as the window fills, it only ever holds or
    // creeps down a little as the window's samples change: no rise and fall.
    let after = &headrooms[usize::try_from(3 * PER_SEC).expect("small")..];
    assert!(
        after.windows(2).all(|pair| pair[1] <= pair[0]),
        "never rises again"
    );
    let spread = after[0] - settled;
    assert!(spread < 100_000, "moved {spread} ns once settled");
}

/// Persistent lateness raises the headroom to the need in one step.
#[test]
fn persistent_lateness_raises_the_headroom_in_one_step() {
    let mut run = Run::new();
    run.frames(10 * PER_SEC, MS / 2, 0);
    assert_eq!(
        run.headroom(),
        MIN_HEADROOM_NS,
        "a light load needs no more"
    );
    // The load jumps to 5 ms. Each late frame drags the queue's worth after
    // it, so a run is the late frame and the queue behind it; the third run
    // raises the headroom all the way.
    let runs = LATE_TRIGGER;
    let queue = usize::try_from(QUEUE_FRAMES).expect("small");
    for _ in 0..=(runs - 1) * (queue + 1) {
        assert_eq!(run.frame(5 * MS, false), MIN_HEADROOM_NS);
    }
    // Read at the next tick, so less up to a period's drift.
    let raised = run.headroom();
    let drift = PERIOD_NS / NS_PER_DRIFT_NS;
    assert!(
        (5 * MS + NEED_MARGIN_NS - drift..=5 * MS + NEED_MARGIN_NS).contains(&raised),
        "straight to the need: {raised} ns"
    );
}

/// A short burst of late frames, as a new scene's first frames, is one run and raises nothing.
#[test]
fn a_burst_of_late_frames_does_not_raise_the_headroom() {
    let mut run = Run::new();
    run.frames(PER_SEC, MS / 2, 0);
    for _ in 0..=QUEUE_FRAMES {
        run.frame(20 * MS, false);
    }
    run.frames(10 * PER_SEC, MS / 2, 0);
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// The frames queued before a rise, scheduled at the old headroom, do not raise it again.
#[test]
fn a_rise_is_not_followed_by_another() {
    let mut run = Run::new();
    let cap = cap_ns(PERIOD_NS, QUEUE_FRAMES);
    // Each frame finishes a queue's worth of ticks after it was scheduled,
    // so the governor sees it only after scheduling the frames behind it.
    let mut queued = std::collections::VecDeque::new();
    let mut raises = Vec::new();
    for _ in 0..2 * PER_SEC {
        let tick = run.tick_ns;
        queued.push_back((tick, run.governor.headroom(tick, cap)));
        if queued.len() > usize::try_from(QUEUE_FRAMES).expect("small") {
            let (scheduled, headroom) = queued.pop_front().expect("queued");
            raises.extend(run.governor.observe(&Finished {
                tick_ns: scheduled,
                presented_ns: scheduled,
                at_ns: scheduled + headroom,
                finish_ns: scheduled + 5 * MS,
                cap_ns: cap,
                queue_frames: QUEUE_FRAMES,
                stalled: false,
            }));
        }
        run.tick_ns += PERIOD_NS;
    }
    assert_eq!(raises.len(), 1, "{raises:?}");
}

/// A heavy load followed by a light one gives the latency back at the drift rate.
#[test]
fn a_lighter_load_drifts_down_at_a_millisecond_a_minute() {
    let mut run = Run::new();
    run.frames(5 * PER_SEC, 6 * MS, 0);
    let heavy = run.headroom();
    assert_eq!(heavy, 6 * MS + NEED_MARGIN_NS);
    // Light frames from here; the heavy ones leave the window after two seconds.
    run.frames(2 * PER_SEC, MS, 0);
    let after_window = run.headroom();
    run.frames(60 * PER_SEC, MS, 0);
    let minute_later = run.headroom();
    let fell = after_window - minute_later;
    assert!(
        (990_000..=1_010_000).contains(&fell),
        "fell {fell} ns in a minute, 1 ms a minute"
    );
    // Long enough and it reaches the light load's need, and stops there.
    run.frames(6 * 60 * PER_SEC, MS, 0);
    assert_eq!(run.headroom(), MS + NEED_MARGIN_NS);
}

/// While no frame is counted, as when every `Present` comes late, the headroom holds.
#[test]
fn the_headroom_holds_while_nothing_is_counted() {
    let mut run = Run::new();
    run.frames(2 * PER_SEC, 4 * MS, 0);
    let raised = run.headroom();
    assert!(raised > 4 * MS);
    for _ in 0..60 * PER_SEC {
        let tick = run.tick_ns;
        run.frame_presented(MS / 2, false, tick + MS);
    }
    assert_eq!(run.headroom(), raised);
}

/// Isolated stalls, and the queue of frames after each, do not raise the headroom.
#[test]
fn isolated_stalls_do_not_raise_the_headroom() {
    let mut run = Run::new();
    run.frames(5 * PER_SEC, MS / 2, 0);
    for _ in 0..20 {
        // A stalled frame and the three after it finish well after their time.
        run.frame(20 * MS, true);
        run.frame(15 * MS, false);
        run.frame(10 * MS, false);
        run.frame(5 * MS, false);
        run.frames(PER_SEC, MS / 2, 0);
    }
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// A late `Present`, or a frame later than the cap, says nothing of the load.
#[test]
fn late_presents_and_frames_past_the_cap_are_not_counted() {
    let mut run = Run::new();
    run.frames(PER_SEC, MS / 2, 0);
    for _ in 0..10 {
        let tick = run.tick_ns;
        run.frame_presented(9 * MS, false, tick + 6 * MS);
        run.frame(cap_ns(PERIOD_NS, QUEUE_FRAMES) + MS, false);
    }
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// One late frame in a while is not persistent lateness.
#[test]
fn an_occasional_late_frame_does_not_raise_the_headroom() {
    let mut run = Run::new();
    for _ in 0..30 {
        run.frames(PER_SEC, MS / 2, 0);
        run.frame(4 * MS, false);
    }
    assert_eq!(run.headroom(), MIN_HEADROOM_NS);
}

/// The headroom never passes the clock's queue of periods.
#[test]
fn the_headroom_is_capped_at_the_queue() {
    let mut run = Run::new();
    let cap = cap_ns(PERIOD_NS, QUEUE_FRAMES);
    run.frames(PER_SEC, cap - MS / 10, 0);
    assert!(run.headroom() <= cap);
    assert_eq!(
        cap_ns(PERIOD_NS, 0),
        PERIOD_NS,
        "an empty queue still holds a frame"
    );
}

/// A rise reports what decided it, and the drift reports itself once a second while moving.
#[test]
fn rises_and_drift_are_reported() {
    let mut run = Run::new();
    run.frames(PER_SEC, MS / 2, 0);
    let mut raise = None;
    while raise.is_none() {
        let tick = run.tick_ns;
        let cap = cap_ns(PERIOD_NS, QUEUE_FRAMES);
        let headroom = run.governor.headroom(tick, cap);
        raise = run.governor.observe(&Finished {
            tick_ns: tick,
            presented_ns: tick,
            at_ns: tick + headroom,
            finish_ns: tick + 4 * MS,
            cap_ns: cap,
            queue_frames: QUEUE_FRAMES,
            stalled: false,
        });
        run.tick_ns += PERIOD_NS;
    }
    let raise = raise.expect("the third run of late frames raises it");
    assert_eq!(raise.from_ns, MIN_HEADROOM_NS);
    assert_eq!(raise.to_ns, 4 * MS + NEED_MARGIN_NS);
    assert_eq!((raise.late, raise.window), (LATE_TRIGGER, LATE_WINDOW));
    assert_eq!(
        raise.slowest_ns,
        4 * MS,
        "the third-slowest frame of the window"
    );
    // Light frames from here: once the heavy ones leave the window it drifts, reported
    // once a second.
    let mut reports = 0;
    for _ in 0..10 * PER_SEC {
        run.frame(MS / 2, false);
        if run.governor.drift_report(run.tick_ns).is_some() {
            reports += 1;
        }
    }
    assert!(
        (8..=10).contains(&reports),
        "{reports} reports in ten seconds"
    );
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

/// A clocked frame of the fake clock at `tick_ns`, pinned to `headroom_ns` (0: learned).
const fn wire(tick_ns: u64, headroom_ns: u64, flags: ScheduleFlags) -> PresentSchedule {
    PresentSchedule {
        tick_ns,
        presented_ns: tick_ns,
        period_ns: PERIOD_NS,
        headroom_ns,
        queue_frames: QUEUE_FRAMES,
        flags,
    }
}

/// A pinned headroom is the frame's, whatever the governor learned, and leaves it alone.
#[test]
fn a_pinned_headroom_overrides_the_governor() {
    let mut run = Run::new();
    run.frames(PER_SEC, 5 * MS, 0);
    let learned = run.headroom();
    assert!(learned > 5 * MS);
    let tick = run.tick_ns;
    let pinned = wire(tick, 2 * MS, ScheduleFlags::RESTART);
    assert_eq!(headroom_for(&mut run.governor, &pinned, tick), 2 * MS);
    assert_eq!(shown_at(&pinned, 2 * MS), tick + 2 * MS);
    assert_eq!(
        run.headroom(),
        learned,
        "a pinned frame does not restart the governor"
    );
    let governed = wire(tick, 0, ScheduleFlags::empty());
    assert_eq!(headroom_for(&mut run.governor, &governed, tick), learned);
    let restarted = wire(tick, 0, ScheduleFlags::RESTART);
    assert_eq!(
        headroom_for(&mut run.governor, &restarted, tick),
        MIN_HEADROOM_NS,
        "a new clock starts over"
    );
}

/// A `Present` later than its tick plus the headroom is shown that long after it came.
#[test]
fn a_late_present_is_shown_a_headroom_after_it_came() {
    let mut late = wire(100 * MS, 0, ScheduleFlags::empty());
    late.presented_ns = 103 * MS;
    assert_eq!(shown_at(&late, 2 * MS), 105 * MS);
    assert_eq!(shown_at(&late, 4 * MS), 104 * MS, "still on its tick");
}
