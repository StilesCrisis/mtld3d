//! The pacer's decisions against fake clocks, and the torture simulator's runs.

use mtld3d_shared::frame_metadata::PresentSchedule;

use super::{
    sim::{self, Display, Disturbance, Kind, Scenario},
    *,
};
use crate::present_clock::ClockPeriod;

const MS: u64 = 1_000_000;

/// A 120 Hz period.
const PERIOD_120_NS: u64 = 8_333_333;

/// A 60 Hz period.
const PERIOD_60_NS: u64 = 16_666_666;

/// The period of a 119.98 Hz clock (a 285.5 MHz pixel clock over 2080 x 1144) and a 60 Hz refresh.
const CLOCK_120_NS: u64 = 8_334_570;
const REFRESH_60_NS: u64 = 16_666_667;

/// TDJ's clock on a 120 Hz panel, and a 60 Hz clock on a 60 Hz display.
const TDJ_ON_120: (u64, u64) = (CLOCK_120_NS, 8_333_333);
const SIXTY_ON_60: (u64, u64) = (16_666_666, 16_666_666);

/// A clocked frame at `tick_ns` of a clock of `period_ns` queueing `queue_frames`.
const fn wire(tick_ns: u64, period_ns: u64, queue_frames: u32) -> PresentSchedule {
    PresentSchedule {
        tick_ns,
        presented_ns: tick_ns,
        period_ns,
        queue_frames,
        reserved: 0,
    }
}

/// At 60 Hz and 120 Hz, whatever the queue, a frame is shown the headroom after its tick.
#[test]
fn the_headroom_is_fixed_at_the_usual_rates() {
    for period in [PERIOD_60_NS, PERIOD_120_NS] {
        for queue in [1, 2, 3] {
            assert_eq!(headroom_for(&wire(100 * MS, period, queue)), HEADROOM_NS);
        }
    }
}

/// A clock whose queue is shorter than the headroom shows its frames at the end of the queue.
#[test]
fn the_headroom_is_capped_at_the_queue() {
    // 240 Hz with one frame queued: a period of 4.17 ms.
    let fast = wire(100 * MS, 4_166_666, 1);
    assert_eq!(headroom_for(&fast), 4_166_666);
    assert_eq!(
        cap_ns(PERIOD_120_NS, 0),
        PERIOD_120_NS,
        "an empty queue still holds a frame"
    );
}

/// A `Present` later than its tick plus the headroom is shown on a later tick, a headroom on.
#[test]
fn a_late_present_is_shown_on_the_first_tick_a_headroom_after_it_came() {
    let mut late = wire(100 * MS, PERIOD_120_NS, 3);
    late.presented_ns = 103 * MS;
    assert_eq!(
        shown_at(&late, 2 * MS),
        102 * MS + PERIOD_120_NS,
        "the tick after its own, the first at least 2 ms after it came"
    );
    assert_eq!(shown_at(&late, 4 * MS), 104 * MS, "still on its tick");
    late.presented_ns = 100 * MS + 2 * PERIOD_120_NS;
    assert_eq!(
        shown_at(&late, 2 * MS),
        102 * MS + 2 * PERIOD_120_NS,
        "a `Present` on a later tick is shown the headroom after that one"
    );
    late.presented_ns = 100 * MS + 2 * PERIOD_120_NS + 1;
    assert_eq!(shown_at(&late, 2 * MS), 102 * MS + 3 * PERIOD_120_NS);
    late.period_ns = 0;
    assert_eq!(
        shown_at(&late, 2 * MS),
        late.presented_ns + 2 * MS,
        "no period to keep to"
    );
}

#[test]
fn only_a_display_slower_than_the_clock_has_surplus_frames() {
    assert_eq!(
        slow_present_ns(CLOCK_120_NS, REFRESH_60_NS),
        Some(12_499_998)
    );
    assert_eq!(slow_present_ns(CLOCK_120_NS, 8_333_333), None, "120 Hz");
    assert_eq!(
        slow_present_ns(REFRESH_60_NS, REFRESH_60_NS),
        None,
        "a 60 Hz clock on a 60 Hz display"
    );
    assert_eq!(slow_present_ns(CLOCK_120_NS, 0), None, "unknown rate");
}

/// Which of the frames due at these microseconds are presented on a 60 Hz display.
fn presented(due_us: impl Iterator<Item = u64>) -> Vec<bool> {
    let mut free = 0;
    due_us
        .map(|us| {
            let due = 1_000_000_000 + us * 1000;
            let shown = !surplus(due, free, REFRESH_60_NS);
            if shown {
                free = next_free(due, free, REFRESH_60_NS);
            }
            shown
        })
        .collect()
}

/// A burst after a stall is presented no faster than the display shows it.
///
/// After a stall every drawable is free, so no frame waits for another and
/// none would give way: the display's refreshes decide which are shown.
#[test]
fn a_burst_after_a_stall_presents_no_more_than_the_display_shows() {
    let shown = presented([0, 49_930, 56_920, 63_720, 71_170, 96_530].into_iter());
    assert_eq!(shown, [true, true, false, true, false, true]);
}

/// Frames that fit no whole number of times in a refresh still give every refresh one.
#[test]
fn frames_of_any_rate_above_the_display_give_every_refresh_one() {
    for period_us in [8_334, 8_960, 9_700, 11_000, 12_500] {
        let frames = 600_000_000 / period_us / 100;
        let count = presented((0..frames).map(|i| i * period_us))
            .iter()
            .filter(|shown| **shown)
            .count();
        let refreshes = usize::try_from(frames * period_us * 1000 / REFRESH_60_NS).expect("small");
        assert!(
            count.abs_diff(refreshes) <= 1,
            "{period_us} us: {count} frames for {refreshes} refreshes"
        );
    }
}

#[test]
fn surplus_is_nothing_without_a_last_frame_or_behind_a_later_one() {
    assert!(!surplus(5, 0, REFRESH_60_NS), "the first frame");
    assert!(
        !surplus(1_000, 10 * REFRESH_60_NS, REFRESH_60_NS),
        "a clock begun again must not drop every frame"
    );
    assert_eq!(
        next_free(1_000, 10 * REFRESH_60_NS, REFRESH_60_NS),
        1_000 + REFRESH_60_NS
    );
}

#[test]
fn a_full_queue_drains_by_one_frame_a_second() {
    const MS: u64 = 1_000_000;
    let slow = slow_present_ns(CLOCK_120_NS, REFRESH_60_NS).expect("a slower display");
    // Presents take a refresh, and frames commit 8 ms past their time.
    let full = || Drain {
        now: 5_008 * MS,
        due: 5_000 * MS,
        last_present: 16_600_000,
        dropped_at: 0,
    };
    let drains = |drain: &Drain| drains(drain, CLOCK_120_NS, slow);
    assert!(drains(&full()));
    assert!(
        !drains(&Drain {
            last_present: 3 * MS,
            ..full()
        }),
        "presents that finish promptly"
    );
    assert!(
        !drains(&Drain {
            now: 5_002 * MS,
            ..full()
        }),
        "a frame about on time"
    );
    assert!(
        !drains(&Drain {
            dropped_at: 4_500 * MS,
            ..full()
        }),
        "one was dropped half a second ago"
    );
    assert!(drains(&Drain {
        dropped_at: 4_000 * MS,
        ..full()
    }));
}

/// A frame is late once it reaches the screen over a refresh and a half after its time.
#[test]
fn a_frame_a_refresh_and_a_half_past_its_time_was_shown_late() {
    const REFRESH_120_NS: u64 = 8_333_333;
    let due = 1_000_000_000;
    assert!(
        !shown_late(due, due + 3_000_000, REFRESH_120_NS),
        "on its refresh"
    );
    assert!(
        !shown_late(due, due + 12_000_000, REFRESH_120_NS),
        "a refresh after its time, as the clock's phase drifts against the panel's"
    );
    assert!(
        shown_late(due, due + 15_900_000, REFRESH_120_NS),
        "behind a frame the display still had to show"
    );
    assert!(!shown_late(due, due - 1_000_000, REFRESH_120_NS), "early");
}

/// A run of late frames drops one, at most once an interval, and not after futile drops.
#[test]
fn a_late_queue_drains_after_a_run_of_late_frames() {
    const S: u64 = 1_000_000_000;
    let due = || LateDrain {
        run: LATE_RUN,
        futile: 0,
        now_ns: 10 * S,
        dropped_at_ns: 0,
        interval_ns: S,
    };
    assert!(late_queue_drains(&due()));
    assert!(
        !late_queue_drains(&LateDrain {
            run: LATE_RUN - 1,
            ..due()
        }),
        "too short a run"
    );
    assert!(
        !late_queue_drains(&LateDrain {
            dropped_at_ns: 10 * S - S / 2,
            ..due()
        }),
        "within the interval of the last drop"
    );
    assert!(late_queue_drains(&LateDrain {
        dropped_at_ns: 9 * S,
        ..due()
    }));
    assert!(
        !late_queue_drains(&LateDrain {
            futile: MAX_FUTILE_DROPS,
            ..due()
        }),
        "drops in a row that left frames as late"
    );
}

/// A drop that left frames as late doubles the next wait, to a cap; one that helped resets it.
#[test]
fn a_drop_that_did_not_help_waits_longer_for_the_next() {
    const S: u64 = 1_000_000_000;
    assert_eq!(next_interval(S, true), 2 * S);
    assert_eq!(next_interval(16 * S, true), MAX_LATE_DRAIN_INTERVAL_NS);
    assert_eq!(
        next_interval(MAX_LATE_DRAIN_INTERVAL_NS, true),
        MAX_LATE_DRAIN_INTERVAL_NS
    );
    assert_eq!(next_interval(8 * S, false), S);
}

/// Shown frames `from..from + n`, all late or all on time; the sequence after them.
fn note_run(late: &mut LateQueue, from: u64, n: u32, is_late: bool) -> u64 {
    for seq in from..from + u64::from(n) {
        late.note_shown(seq, is_late);
    }
    from + u64::from(n)
}

/// The late queue counts its runs from presented handlers and judges a drop by the frame after it.
#[test]
fn the_late_queue_counts_a_run_and_judges_its_drops() {
    const S: u64 = 1_000_000_000;
    let mut late = LateQueue::new();
    let next = note_run(&mut late, 1, LATE_RUN - 1, true);
    assert!(!late.drains(next, 10 * S), "one frame short of a run");
    late.note_shown(next, false);
    let next = note_run(&mut late, next + 1, LATE_RUN, true);
    assert!(late.drains(next, 10 * S), "a whole run of late frames");
    assert!(!late.drains(next + 1, 10 * S), "the drop restarted the run");
    // A frame committed before the drop says nothing of it.
    late.note_shown(next - 1, true);
    // The first frame after it, still late: the drop did not help.
    let after = note_run(&mut late, next + 1, LATE_RUN + 1, true);
    assert!(
        !late.drains(after, 11 * S),
        "a second after a drop that did not help"
    );
    assert!(late.drains(after, 12 * S), "two seconds after it");
    // The first frame after this one on time: the wait is a second again.
    late.note_shown(after + 1, false);
    let next = note_run(&mut late, after + 2, LATE_RUN, true);
    assert!(late.drains(next, 13 * S));
}

/// Drops that leave frames as late stop until a run of frames is on time again.
#[test]
fn futile_drops_stop_until_frames_are_on_time() {
    let mut late = LateQueue::new();
    let mut seq = 1;
    let mut now = 10_000_000_000;
    for _ in 0..MAX_FUTILE_DROPS {
        seq = note_run(&mut late, seq, LATE_RUN, true);
        assert!(late.drains(seq, now));
        // The frame after the drop, and a run behind it: all still late.
        seq = note_run(&mut late, seq + 1, LATE_RUN, true);
        now += MAX_LATE_DRAIN_INTERVAL_NS;
    }
    assert!(
        !late.drains(seq, now),
        "a latency no drop shortens costs only a few frames"
    );
    // A short spell on time is not enough; a whole run is.
    seq = note_run(&mut late, seq, LATE_RUN - 1, false);
    seq = note_run(&mut late, seq, LATE_RUN, true);
    assert!(!late.drains(seq, now));
    seq = note_run(&mut late, seq, LATE_RUN, false);
    seq = note_run(&mut late, seq, LATE_RUN, true);
    assert!(late.drains(seq, now), "frames were on time again");
}

/// Frames shown `offsets_us` after their times, from sequence `from`; the sequence after them.
fn note_offsets(
    late: &mut LateQueue,
    from: u64,
    (period, refresh): (u64, u64),
    offsets_us: &[(u64, bool)],
) -> u64 {
    let mut seq = from;
    for &(offset_us, hitch) in offsets_us {
        let due_ns = 1_000_000_000 + seq * period;
        late.note_frame(
            seq,
            &ShownFrame {
                due_ns,
                shown_ns: due_ns + offset_us * 1000,
                refresh_ns: refresh,
                period_ns: period,
                hitch,
            },
        );
        seq += 1;
    }
    seq
}

/// A queue a hitch deepened by one frame drops a frame at once, with no run of late frames first.
///
/// Frames on a 120 Hz panel reach it 4.0 to 12.3 ms after their times as the
/// clock's phase drifts, so one held a refresh behind another can still be
/// under a refresh and a half late: 4.0 ms before a hitch, 12.36 ms after.
#[test]
fn a_queue_a_hitch_deepened_drops_a_frame_at_once() {
    const S: u64 = 1_000_000_000;
    let mut late = LateQueue::new();
    let steady = [(4_000, false); 40];
    let seq = note_offsets(&mut late, 1, TDJ_ON_120, &steady);
    assert!(!late.drains(seq, 10 * S), "on time");
    let seq = note_offsets(
        &mut late,
        seq,
        TDJ_ON_120,
        &[(4_000, true), (12_360, false), (12_360, false)],
    );
    assert!(late.drains(seq, 10 * S), "a refresh deeper after a hitch");
    assert!(!late.drains(seq + 1, 10 * S), "one drop for it");
    // The frame after the drop is back on its refresh: the drop helped.
    let seq = note_offsets(&mut late, seq + 1, TDJ_ON_120, &[(4_000, false); 4]);
    let seq = note_offsets(
        &mut late,
        seq,
        TDJ_ON_120,
        &[(4_000, true), (12_360, false), (12_360, false)],
    );
    assert!(
        late.drains(seq, 10 * S + S / 10),
        "a second hitch soon after"
    );
}

/// At 60 Hz on 60 Hz no phase drift shows a frame a refresh later, so no hitch need be seen.
#[test]
fn at_one_rate_a_frame_a_refresh_later_than_the_last_is_a_queue() {
    let mut late = LateQueue::new();
    let mut offsets = vec![(9_000, false); 40];
    offsets.extend([(25_667, false), (25_667, false)]);
    let seq = note_offsets(&mut late, 1, SIXTY_ON_60, &offsets);
    assert!(late.drains(seq, 10_000_000_000));
}

/// The clock's phase wrapping a refresh on a slightly faster panel drops nothing.
///
/// 119.982 Hz on 120 Hz: each frame reaches the screen 1.24 us sooner after
/// its time than the last, until one goes a refresh later. The display shows
/// one frame twice then, with no queue behind it.
#[test]
fn the_clock_wrapping_across_a_refresh_drops_nothing() {
    let mut late = LateQueue::new();
    // From 12.3 ms down to 4.0 ms, then a refresh later.
    let offsets: Vec<(u64, bool)> = (0..6_700)
        .map(|i| (12_300 - i * 124 / 100, false))
        .chain((0..200).map(|i| (12_330 - i * 124 / 100, false)))
        .collect();
    let mut seq = 1;
    for chunk in offsets.chunks(10) {
        seq = note_offsets(&mut late, seq, TDJ_ON_120, chunk);
        assert!(
            !late.drains(seq, 10_000_000_000 + seq * CLOCK_120_NS),
            "frame {seq}"
        );
    }
}

/// A frame late on its own, with the next on time again, drops nothing; jitter drops nothing.
#[test]
fn one_late_frame_or_jitter_drops_nothing() {
    let mut late = LateQueue::new();
    let mut offsets: Vec<(u64, bool)> = (0..300)
        .map(|i| (6_000 + (i * 7_919) % 900, false))
        .collect();
    offsets.extend([
        (6_100, true),
        (14_500, false),
        (6_200, false),
        (6_300, false),
    ]);
    for (period, refresh) in [TDJ_ON_120, SIXTY_ON_60] {
        let seq = note_offsets(&mut late, 1, (period, refresh), &offsets);
        assert!(!late.drains(seq, 10_000_000_000));
    }
}

/// Drops for a deepened queue that leave frames as late stop after a few.
#[test]
fn futile_drops_for_a_deepened_queue_stop() {
    let mut late = LateQueue::new();
    let mut seq = note_offsets(&mut late, 1, TDJ_ON_120, &[(4_000, false); 40]);
    let mut base = 4_000;
    for drop in 0..=MAX_FUTILE_DROPS {
        seq = note_offsets(
            &mut late,
            seq,
            TDJ_ON_120,
            &[(base, true), (base + 8_340, false), (base + 8_340, false)],
        );
        let dropped = late.drains(seq, 10_000_000_000);
        assert_eq!(dropped, drop < MAX_FUTILE_DROPS, "drop {drop}");
        // A compositor's latency no drop shortens: the frame after is as late.
        base += 8_340;
        seq = note_offsets(&mut late, seq + 1, TDJ_ON_120, &[(base, false); 2]);
    }
}

/// Runs `seeds` generated scenarios of `frames` frames; fails on a violation no known class claims.
///
/// The failure names the seed and the scenario, then the scenario shrunk to
/// the fewest frames and disturbances that still break the invariant, with
/// the frames around the violation. Returns the count of each known class.
fn torture(seeds: std::ops::Range<u64>, frames: u32) -> Vec<(String, usize)> {
    let mut classes: Vec<(String, usize)> = Vec::new();
    for seed in seeds {
        let scenario = Scenario::generate(seed, frames, seed % 4 != 0);
        let run = sim::run(&scenario);
        for v in sim::check(&scenario, &run) {
            let Some(class) = sim::known(&scenario, &run, &v) else {
                panic!("{}", sim::report(&scenario, &v));
            };
            let key = format!("{class} | {} | {}", v.invariant, scenario.class());
            match classes.iter_mut().find(|e| e.0 == key) {
                Some(entry) => entry.1 += 1,
                None => classes.push((key, 1)),
            }
        }
    }
    classes.sort();
    classes
}

/// A number from the environment, or `default`.
fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Generated scenarios break no invariant but the known ones: the fast set, in every test run.
#[test]
fn torture_fast() {
    torture(0..500, 3000);
}

/// The long set: 10 000 scenarios of 50 s at 120 Hz, or `TORTURE_SEEDS` and `TORTURE_FRAMES`.
///
/// `make test-long` runs it in release, where it takes seconds; it prints
/// how often each known class turned up.
#[test]
#[ignore = "long: run with make test-long"]
fn torture_long() {
    let seeds = env_or("TORTURE_SEEDS", 10_000);
    let frames = u32::try_from(env_or("TORTURE_FRAMES", 6000)).expect("a frame count");
    for (key, count) in torture(0..seeds, frames) {
        eprintln!("{count:>5}  {key}");
    }
}

/// Fails with the frames around the first violation of `scenario`, if it has one.
fn assert_paced(scenario: &Scenario) {
    assert_paced_but(scenario, &[]);
}

/// Fails with the frames around the first violation of `scenario` of no known class in `but`.
fn assert_paced_but(scenario: &Scenario, but: &[&str]) {
    let run = sim::run(scenario);
    let violations = sim::check(scenario, &run);
    let other = violations
        .iter()
        .find(|v| sim::known(scenario, &run, v).is_none_or(|class| !but.contains(&class)));
    if let Some(v) = other {
        panic!(
            "{}\n  violated: {} at frame {} ({})\n{}",
            scenario.summary(),
            v.invariant,
            v.frame,
            v.detail,
            sim::frames_around(&run, scenario, v.frame)
        );
    }
}

/// A steady 120 Hz game on a 240 Hz display with 4.1 ms of compositor latency loses a frame.
///
/// Every frame is shown on its slot, but the slot is more than one and a
/// half refreshes after the frame's time, which [`shown_late`] reads as late;
/// after [`LATE_RUN`] of them the late queue drops a frame nothing queued.
#[test]
#[ignore = "known: late threshold below the compositor's latency"]
fn a_frame_on_its_slot_is_not_late() {
    assert_paced(&Scenario::generate(0x2, 3000, true).with(285, Vec::new()));
}

/// A steady 119.98 Hz game on a 59.94 Hz display shows the older of two frames on a refresh.
///
/// Two frames are due on each refresh; the presenter commits the older as
/// soon as a drawable is free, before the newer one's time.
#[test]
#[ignore = "known: older frame committed before a newer one due on its refresh"]
fn the_newest_frame_due_on_a_refresh_is_shown() {
    assert_paced(&Scenario::generate(0x0, 3000, false).with(52, Vec::new()));
}

/// A steady 119.98 Hz game on a 59.94 Hz display falls a refresh behind when the phase wraps.
///
/// The frame whose refresh the drift takes is shown on the next one, and
/// every frame after it a refresh after its slot until a surplus drop.
#[test]
#[ignore = "known: drift wrap on a display slower than the clock"]
fn a_drift_wrap_on_a_slower_display_costs_one_frame() {
    assert_paced(&Scenario::generate(0x3b, 3000, true).with(203, Vec::new()));
}

/// A steady 60 Hz game on a 59.94 Hz display has a frame dropped every 4.2 s, not every 16.7 s.
///
/// The display needs one frame fewer each refresh of drift; [`surplus`]
/// drops one each quarter refresh, against a grid [`next_free`] counts from
/// the frames' times.
#[test]
#[ignore = "known: surplus drops on a display a little slower than the clock"]
fn a_display_a_little_slower_than_the_clock_drops_only_what_it_must() {
    assert_paced(&Scenario::generate(0x38, 6000, false).with(5818, Vec::new()));
}

/// A steady 120 Hz game on a free adaptive panel whose shortest interval is the period.
///
/// A frame of the clock's first ticks starts the panel's interval late, and
/// every frame after it keeps that delay: the panel cannot refresh sooner.
#[test]
#[ignore = "known: free adaptive panel at the clock's rate keeps a delay"]
fn a_free_adaptive_panel_at_the_clock_rate_shows_frames_on_their_slots() {
    assert_paced(&Scenario::generate(0x19, 3000, true).with(61, Vec::new()));
}

/// After late GPU work on a 59.94 Hz display, a 119.98 Hz game stays a refresh behind.
#[test]
#[ignore = "known: queue a disturbance left on a slower display stays"]
fn a_queue_on_a_slower_display_is_taken_out() {
    let late = Disturbance {
        frame: 306,
        kind: Kind::GpuLate {
            frames: 18,
            extra_ns: 5_127_011,
        },
    };
    assert_paced(&Scenario::generate(0x69, 3000, true).with(363, vec![late]));
}

/// A steady 119.98 Hz game on 120 Hz keeps the clock's first queue for 2 s.
///
/// The first frames are a refresh behind their slots, which the late queue
/// sees only once the drift has taken them past one and a half refreshes
/// after their times.
#[test]
#[ignore = "known: queue the clock's first ticks left outlasts the recovery window"]
fn the_first_queue_is_taken_out_at_once() {
    assert_paced(&Scenario::generate(0xae, 3000, true).with(61, Vec::new()));
}

/// After late GPU work at 120 Hz on 120 Hz, the queue it left stays for 130 frames.
#[test]
#[ignore = "known: queue a disturbance left outlasts the recovery window"]
fn a_queue_late_gpu_work_left_is_taken_out_at_once() {
    let late = Disturbance {
        frame: 2689,
        kind: Kind::GpuLate {
            frames: 8,
            extra_ns: 11_394_751,
        },
    };
    assert_paced(&Scenario::generate(0xee, 3000, true).with(2844, vec![late]));
}

/// A game at a fixed rate on a fixed display, with a hitch of `hitch_ticks` at frame 200 (0: none).
fn at_rate(clock: ClockPeriod, display: ClockPeriod, phase: u64, hitch_ticks: u32) -> Scenario {
    let hitch = Disturbance {
        frame: 200,
        kind: Kind::Hitch { ticks: hitch_ticks },
    };
    Scenario {
        seed: 0,
        clock,
        display: Display::Fixed {
            period: display,
            phase_ns: display.whole_ns() * phase / 8,
        },
        queue_frames: 3,
        latency_ns: 4 * MS,
        frames: 400,
        cpu_permille: 400,
        gpu_ns: MS,
        wake_ns: 50_000,
        shown_jitter_ns: 0,
        disturbances: if hitch_ticks == 0 {
            Vec::new()
        } else {
            vec![hitch]
        },
    }
}

/// TDJ's 119.982 Hz clock on 120 Hz, and 60 Hz on 60 Hz.
fn at_the_display_rate() -> [(ClockPeriod, ClockPeriod); 2] {
    [
        (
            ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period"),
            ClockPeriod::from_hz(120, 1).expect("a rate"),
        ),
        (
            ClockPeriod::from_hz(60, 1).expect("a rate"),
            ClockPeriod::from_hz(60, 1).expect("a rate"),
        ),
    ]
}

/// After a hitch at the display's rate, the frames that lost their refresh are dropped, not queued.
///
/// Within [`sim::K`] frames of the game being on its ticks again every
/// frame is on its slot, at every phase of the display. The first frame
/// back on its tick can share its refresh with the last caught-up frame,
/// which was committed before it came and is shown in its place
/// ([`the_newest_frame_due_on_a_refresh_is_shown`]). The queue the clock's
/// first ticks leave is a known failure of its own
/// ([`the_first_queue_is_taken_out_at_once`]). Both are allowed here.
#[test]
fn frames_after_a_hitch_at_the_display_rate_keep_their_slots() {
    for (clock, display) in at_the_display_rate() {
        for hitch_ticks in [1, 5] {
            for phase in 0..8 {
                assert_paced_but(
                    &at_rate(clock, display, phase, hitch_ticks),
                    &[sim::KNOWN_FIRST_QUEUE, sim::KNOWN_COMMIT_EARLY],
                );
            }
        }
    }
}

/// A game on time at the display's rate never has a frame dropped, through the clock's drift.
///
/// 70 s at 119.982 Hz on 120 Hz takes the clock's phase across a whole
/// refresh once, where the display shows one frame twice. The first queue
/// is allowed, as above.
#[test]
fn frames_on_time_at_the_display_rate_are_never_dropped() {
    for (clock, display) in at_the_display_rate() {
        for phase in [0, 3, 6] {
            let frames = u32::try_from(70 * 1_000_000_000 / clock.whole_ns()).expect("small");
            let scenario = at_rate(clock, display, phase, 0).with(frames, Vec::new());
            assert_paced_but(&scenario, &[sim::KNOWN_FIRST_QUEUE]);
        }
    }
}

/// At a half or a quarter of the display's rate, each frame holds the screen as long, hitch or not.
///
/// 60 or 30 Hz on 120 Hz: two or four refreshes a frame, every frame on its
/// slot within [`sim::K`] frames of a 1- or 5-tick hitch, at every phase.
#[test]
fn a_clock_a_whole_fraction_of_the_display_rate_shows_each_frame_as_long() {
    let display = ClockPeriod::from_hz(120, 1).expect("a rate");
    for hz in [60, 30] {
        let clock = ClockPeriod::from_hz(hz, 1).expect("a rate");
        for hitch_ticks in [0, 1, 5] {
            for phase in 0..8 {
                assert_paced(&at_rate(clock, display, phase, hitch_ticks));
            }
        }
    }
}
