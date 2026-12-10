//! The pacer's decisions against fake clocks, and the torture simulator's runs.

use super::sim::{self, Display, Disturbance, Kind, Scenario};
use crate::present_clock::ClockPeriod;

const MS: u64 = 1_000_000;

/// The period of a 119.98 Hz clock (a 285.5 MHz pixel clock over 2080 x 1144).
const CLOCK_120_NS: u64 = 8_334_570;

/// The most generated scenarios in a thousand that may break an invariant.
///
/// The pacer knows the compositor's latency only between bounds, and three
/// things it cannot tell apart from the reports alone are behind what is
/// left: a frame whose time falls within those bounds of a refresh, shown on
/// either; a frame late behind a queue against one late at a slow
/// compositor, told apart by a dropped frame some frames after; and a
/// compositor of 1.5 ms or more (no Mac's own panel has shown one) on a
/// display every refresh of which is taken, where no miss narrows the
/// bounds. The survey ([`torture_survey`]) names each one by scenario.
const BROKEN_PER_MILLE: usize = 40;

/// Runs `seeds` generated scenarios of `frames` frames; returns how many broke an invariant.
///
/// Fails if more than [`BROKEN_PER_MILLE`] did.
fn torture(seeds: std::ops::Range<u64>, frames: u32) -> usize {
    let count = usize::try_from(seeds.end - seeds.start).expect("a seed count");
    let mut broken = Vec::new();
    for seed in seeds {
        let scenario = Scenario::generate(seed, frames, !seed.is_multiple_of(4));
        let run = sim::run(&scenario);
        if let Some(v) = sim::check(&scenario, &run).first() {
            broken.push(format!("{seed:x}: {} | {}", v.invariant, scenario.class()));
        }
    }
    assert!(
        broken.len() * 1000 <= count * BROKEN_PER_MILLE,
        "{} of {count} scenarios broke an invariant:\n{}",
        broken.len(),
        broken.join("\n")
    );
    broken.len()
}

/// A number from the environment, or `default`.
fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Generated scenarios keep the invariants, but for the few the budget allows: the fast set.
#[test]
fn torture_fast() {
    torture(0..500, 3000);
}

/// The long set: 10 000 scenarios of 50 s at 120 Hz, or `TORTURE_SEEDS` and `TORTURE_FRAMES`.
///
/// `make test-long` runs it in release, where it takes seconds.
#[test]
#[ignore = "long: run with make test-long"]
fn torture_long() {
    let seeds = env_or("TORTURE_SEEDS", 10_000);
    let frames = u32::try_from(env_or("TORTURE_FRAMES", 6000)).expect("a frame count");
    let broken = torture(0..seeds, frames);
    eprintln!("{broken} of {seeds} scenarios broke an invariant");
}

/// Counts the violations of generated scenarios by invariant and scenario class.
///
/// It does not fail; `TORTURE_SEEDS` and `TORTURE_FRAMES` as for the long set.
///
/// For tuning the pacer: it prints each count with the first few seeds.
#[test]
#[ignore = "survey: run by hand in release"]
fn torture_survey() {
    let seeds = env_or("TORTURE_SEEDS", 2000);
    let frames = u32::try_from(env_or("TORTURE_FRAMES", 3000)).expect("a frame count");
    let mut classes: Vec<(String, usize, Vec<u64>)> = Vec::new();
    let mut failed = 0;
    for seed in 0..seeds {
        let scenario = Scenario::generate(seed, frames, !seed.is_multiple_of(4));
        let run = sim::run(&scenario);
        let violations = sim::check(&scenario, &run);
        failed += usize::from(!violations.is_empty());
        for v in violations {
            if std::env::var_os("SURVEY_FRAMES").is_some() {
                eprintln!("frame {:x} {} {}", seed, v.frame, v.invariant);
            }
            let slow = if scenario.latency_ns > 1_000_000 {
                "slow"
            } else {
                "mac"
            };
            let key = format!("{} | {} | {slow}", v.invariant, scenario.class());
            match classes.iter_mut().find(|e| e.0 == key) {
                Some(entry) => {
                    entry.1 += 1;
                    if entry.2.len() < 4 {
                        entry.2.push(seed);
                    }
                }
                None => classes.push((key, 1, vec![seed])),
            }
        }
    }
    classes.sort_by_key(|a| std::cmp::Reverse(a.1));
    eprintln!("{failed} of {seeds} scenarios broke an invariant");
    for (key, count, seeds) in classes {
        eprintln!("{count:>5}  {key}  {seeds:x?}");
    }
}

/// Runs the survey's scenario of seed `TORTURE_SEED` (hex) alone, with its report on failure.
#[test]
#[ignore = "survey: run by hand"]
fn torture_one() {
    let seed = std::env::var("TORTURE_SEED")
        .ok()
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0);
    let frames = u32::try_from(env_or("TORTURE_FRAMES", 3000)).expect("a frame count");
    let scenario = Scenario::generate(seed, frames, !seed.is_multiple_of(4));
    if let Ok(around) = std::env::var("TORTURE_AROUND") {
        let center = around.parse().expect("a frame number");
        eprintln!(
            "{}",
            sim::frames_around(&sim::run(&scenario), &scenario, center)
        );
    }
    assert_paced(&scenario);
}

/// Fails with the frames around the first violation of `scenario`, if it has one.
fn assert_paced(scenario: &Scenario) {
    assert_paced_but(scenario, |_| false);
}

/// Fails with the frames around the first violation of `scenario` that `allowed` does not pass.
fn assert_paced_but(scenario: &Scenario, allowed: impl Fn(&sim::Violation) -> bool) {
    let run = sim::run(scenario);
    let violations = sim::check(scenario, &run);
    if let Some(v) = violations.iter().find(|v| !allowed(v)) {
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

/// A steady 120 Hz game on a 240 Hz display with 4.1 ms of compositor latency loses no frame.
///
/// Every frame is shown on its slot, more than one and a half refreshes
/// after its time: a compositor's latency, which no drop shortens.
#[test]
fn a_frame_on_its_slot_is_not_late() {
    assert_paced(&Scenario::generate(0x2, 3000, true).with(285, Vec::new()));
}

/// A steady 119.98 Hz game on a 59.94 Hz display shows the newer of two frames due on a refresh.
#[test]
fn the_newest_frame_due_on_a_refresh_is_shown() {
    assert_paced(&Scenario::generate(0x0, 3000, false).with(52, Vec::new()));
}

/// A steady 119.98 Hz game on a 59.94 Hz display stays on its slots when the phase wraps.
///
/// The frame whose refresh the drift takes gives way; none after it is
/// shown a refresh after its slot.
#[test]
fn a_drift_wrap_on_a_slower_display_costs_one_frame() {
    assert_paced(&Scenario::generate(0x3b, 3000, true).with(203, Vec::new()));
}

/// A steady 60 Hz game on a 59.94 Hz display has a frame dropped every 16.7 s and no more often.
///
/// The display needs one frame fewer each refresh of drift.
#[test]
fn a_display_a_little_slower_than_the_clock_drops_only_what_it_must() {
    assert_paced(&Scenario::generate(0x38, 6000, false).with(5818, Vec::new()));
}

/// A steady 120 Hz game on a free adaptive panel whose shortest interval is the period.
///
/// A frame of the clock's first ticks starts the panel's interval late, and
/// every frame after it would keep that delay, as the panel cannot refresh
/// sooner: the queue test takes it out.
#[test]
fn a_free_adaptive_panel_at_the_clock_rate_shows_frames_on_their_slots() {
    assert_paced(&Scenario::generate(0x19, 3000, true).with(61, Vec::new()));
}

/// After late GPU work on a 59.94 Hz display, a 119.98 Hz game is back on its slots.
#[test]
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

/// A steady 119.98 Hz game on 120 Hz does not keep the queue the clock's first frames leave.
#[test]
fn the_first_queue_is_taken_out_at_once() {
    assert_paced(&Scenario::generate(0xae, 3000, true).with(61, Vec::new()));
}

/// After late GPU work at 120 Hz on 120 Hz, the queue it left is taken out.
#[test]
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
        latency_jitter_ns: 0,
        latency_jitter_permille: 0,
        disturbances: if hitch_ticks == 0 {
            Vec::new()
        } else {
            vec![hitch]
        },
        work_ns: Vec::new(),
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
/// frame is on its slot, at every phase of the display. At a compositor
/// latency of 4 ms the last caught-up frame can be shown on the refresh the
/// first frame back on its tick was due for: which of two refreshes it
/// makes lies within the latency's bounds, which no frame has narrowed yet.
#[test]
fn frames_after_a_hitch_at_the_display_rate_keep_their_slots() {
    for (clock, display) in at_the_display_rate() {
        for hitch_ticks in [1, 5] {
            for phase in 0..8 {
                let slow = at_rate(clock, display, phase, hitch_ticks);
                let caught_up = 200..=200 + usize::try_from(hitch_ticks + sim::K).expect("small");
                assert_paced_but(&slow, |v| {
                    v.invariant.starts_with("newest wins") && caught_up.contains(&v.frame)
                });
                let mut mac = at_rate(clock, display, phase, hitch_ticks);
                mac.latency_ns = 50_000;
                assert_paced(&mac);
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
            assert_paced(&scenario);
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

/// A clock on a `ProMotion` panel at phase `phase` eighths of a tick.
///
/// The compositor takes `latency_ns`, and up to `jitter_ns` more for
/// `permille` thousandths of the frames.
fn on_promotion(
    clock: ClockPeriod,
    phase: u64,
    latency_ns: u64,
    jitter_ns: u64,
    permille: u32,
    told_ticks: u64,
) -> Scenario {
    Scenario {
        display: Display::ProMotion {
            phase_ns: sim::PROMOTION_TICK_NS * phase / 8,
            told_ticks,
            judder: false,
        },
        latency_ns,
        latency_jitter_ns: jitter_ns,
        latency_jitter_permille: permille,
        frames: 1200,
        ..at_rate(clock, ClockPeriod::from_hz(120, 1).expect("a rate"), 0, 0)
    }
}

/// The rates a `ProMotion` panel shows games at: 60 Hz, a cabinet's 59.94, TDJ's 119.982 and 120.
fn promotion_clocks() -> Vec<ClockPeriod> {
    vec![
        ClockPeriod::from_hz(60, 1).expect("a rate"),
        ClockPeriod::from_hz(60_000, 1001).expect("a rate"),
        ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period"),
        ClockPeriod::from_hz(120, 1).expect("a rate"),
    ]
}

/// Gaps between frames shown after the first `settle` more than 2 ms off the clock's period.
fn uneven_gaps(scenario: &Scenario, settle: usize) -> usize {
    let run = sim::run(scenario);
    let shown: Vec<(u64, u64)> = run
        .frames
        .iter()
        .skip(settle)
        .filter_map(|f| f.shown_ns().map(|s| (f.ideal_ns(), s)))
        .collect();
    shown
        .windows(2)
        .filter(|w| {
            let gap = w[1].1 - w[0].1;
            let period = w[1].0 - w[0].0;
            gap.abs_diff(period) > 2_000_000
        })
        .count()
}

/// On a `ProMotion` panel frames come evenly, whatever the compositor's latency and its spread.
///
/// A frame a hair late for a tick is shown on the next, and the frames after
/// it follow: a model of whole refreshes reads that off its grid, and frames
/// come 12.5 and 20.8 ms apart in turn at 60 Hz. Each frame is handed a time
/// inside its tick instead, and the drift of a clock not a whole number of
/// ticks long (59.94 Hz) carries it across a tick only a few times.
#[test]
fn on_a_promotion_panel_frames_come_evenly() {
    let settle = 480;
    // Told the panel's fastest refresh (two ticks), or a 60 Hz game's display
    // mode (four), as a host that names the game's mode does.
    let told = |clock: ClockPeriod| {
        if clock.whole_ns() > 3 * sim::PROMOTION_TICK_NS {
            vec![2, 4]
        } else {
            vec![2]
        }
    };
    for clock in promotion_clocks() {
        for (told_ticks, phase) in told(clock)
            .into_iter()
            .flat_map(|told| (0..8).map(move |phase| (told, phase)))
        {
            for (latency, jitter, permille) in [
                (50_000, 0, 0),
                (300_000, 1_200_000, 500),
                (1_000_000, 1_000_000, 200),
            ] {
                let scenario = on_promotion(clock, phase, latency, jitter, permille, told_ticks);
                assert_paced(&scenario);
                // The drift across the run's ticks, a gap a tick out for each, and two for learning.
                let ticks = clock.whole_ns().div_ceil(sim::PROMOTION_TICK_NS);
                let drift = (ticks * sim::PROMOTION_TICK_NS).abs_diff(clock.whole_ns())
                    * u64::from(scenario.frames - u32::try_from(settle).expect("small"));
                let allowed = usize::try_from(drift / sim::PROMOTION_TICK_NS).expect("small") + 3;
                let uneven = uneven_gaps(&scenario, settle);
                assert!(
                    uneven <= allowed,
                    "{uneven} uneven gaps, {allowed} allowed\n{}",
                    scenario.summary()
                );
            }
        }
    }
}

/// Clocks and displays of rates a hair apart, a whole multiple apart, and neither.
fn odd_pairs() -> Vec<(ClockPeriod, ClockPeriod)> {
    let hz = |n, d| ClockPeriod::from_hz(n, d).expect("a rate");
    let tdj = ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period");
    vec![
        (hz(60, 1), hz(60_000, 1001)),
        (hz(60_000, 1001), hz(60, 1)),
        (hz(60, 1), hz(240, 1)),
        (hz(60, 1), tdj),
        (tdj, hz(60, 1)),
        (hz(60, 1), hz(144, 1)),
        (tdj, hz(144, 1)),
        (hz(30, 1), hz(120, 1)),
        (tdj, hz(240, 1)),
    ]
}

/// Odd pairs of clock and display rate keep every invariant, steady and after a hitch.
///
/// 40 s each, long enough for 60 Hz on 59.94 Hz to drift across a whole
/// refresh twice, at a compositor latency a Mac's own panel shows (50 us).
#[test]
fn odd_clocks_keep_pace() {
    let mut failed = Vec::new();
    for (clock, display) in odd_pairs() {
        for hitch_ticks in [0, 1, 5] {
            for phase in 0..8 {
                let frames = u32::try_from(40 * 1_000_000_000 / clock.whole_ns()).expect("small");
                let mut scenario = at_rate(clock, display, phase, hitch_ticks);
                scenario.latency_ns = 50_000;
                scenario.frames = frames;
                let run = sim::run(&scenario);
                if let Some(v) = sim::check(&scenario, &run).first() {
                    failed.push(format!(
                        "{} hitch {hitch_ticks} phase {phase}: {} at frame {} ({})",
                        scenario.class(),
                        v.invariant,
                        v.frame,
                        v.detail
                    ));
                }
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Runs one case of [`odd_clocks_keep_pace`] alone: `ODD_PAIR`, `ODD_HITCH` and `ODD_PHASE`.
#[test]
#[ignore = "survey: run by hand"]
fn odd_one() {
    let (clock, display) = odd_pairs()[usize::try_from(env_or("ODD_PAIR", 0)).expect("small")];
    let hitch = u32::try_from(env_or("ODD_HITCH", 0)).expect("small");
    let mut scenario = at_rate(clock, display, env_or("ODD_PHASE", 0), hitch);
    scenario.latency_ns = 50_000;
    scenario.frames = u32::try_from(40 * 1_000_000_000 / clock.whole_ns()).expect("small");
    assert_paced(&scenario);
}

/// The work of each frame of a played game's trace: `work` in microseconds, first on each line.
fn recorded_work(trace: &str) -> Vec<u64> {
    trace
        .lines()
        .filter_map(|line| line.split(',').next()?.parse::<u64>().ok())
        .map(|us| us * 1000)
        .collect()
}

/// The displays a recorded game is replayed on: fixed at each rate, and a free adaptive panel.
fn replay_displays() -> Vec<Display> {
    let mut displays: Vec<Display> = sim::display_rates()
        .into_iter()
        .map(|period| Display::Fixed {
            period,
            phase_ns: period.whole_ns() * 3 / 8,
        })
        .collect();
    displays.push(Display::Free {
        min_ns: 8_333_333,
        max_ns: 41_666_666,
    });
    displays
}

/// `work_ns` of a game on `clock`, replayed on `display` at a Mac panel's latency.
fn replay(clock: ClockPeriod, display: Display, work_ns: Vec<u64>) -> Scenario {
    Scenario {
        seed: 0,
        clock,
        display,
        queue_frames: 3,
        latency_ns: 50_000,
        frames: u32::try_from(work_ns.len()).expect("small"),
        cpu_permille: 0,
        gpu_ns: 2 * MS,
        wake_ns: 100_000,
        shown_jitter_ns: 50_000,
        latency_jitter_ns: 0,
        latency_jitter_permille: 0,
        disturbances: Vec::new(),
        work_ns,
    }
}

/// The played games' traces: the clock each ran on, and its frames.
fn played() -> [(&'static str, ClockPeriod, &'static str); 3] {
    let tdj = ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period");
    let ldj = ClockPeriod::from_hz(60, 1).expect("a rate");
    [
        ("tdj", tdj, include_str!("traces/tdj_menus_and_song.trace")),
        ("ldj", ldj, include_str!("traces/ldj_menus_and_song.trace")),
        (
            "sinobuz",
            ldj,
            include_str!("traces/ldj_sinobuz_menus_and_song.trace"),
        ),
    ]
}

/// The most frames of a replayed game that may break an invariant, in ten thousand.
///
/// Over 31 recorded sessions on these displays, 11 frames of 4.19 million
/// did, none more than twice in a replay; they are not each accounted for.
const REPLAY_BROKEN_PER_10K: usize = 5;

/// Games as they were played, through menus and a song, keep their pace on every display.
///
/// Each frame's work is the recording's, so the game's own limiter, its
/// loads and its hitches come as they did; the display is the simulator's.
#[test]
fn played_games_keep_pace_on_every_display() {
    let mut failed = Vec::new();
    for (name, clock, trace) in played() {
        failed.extend(replay_on_every_display(name, clock, &recorded_work(trace)));
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Replays `work_ns` on every display; a line for each that breaks more than the budget.
fn replay_on_every_display(name: &str, clock: ClockPeriod, work_ns: &[u64]) -> Vec<String> {
    let mut failed = Vec::new();
    for display in replay_displays() {
        let scenario = replay(clock, display, work_ns.to_vec());
        let run = sim::run(&scenario);
        let violations = sim::check(&scenario, &run);
        let mut frames: Vec<usize> = violations.iter().map(|v| v.frame).collect();
        frames.dedup();
        if std::env::var_os("REPLAY_COUNTS").is_some() {
            eprintln!(
                "{:>3} of {:>6}  {name} | {}",
                frames.len(),
                work_ns.len(),
                scenario.class()
            );
        }
        if frames.len() * 10_000 > work_ns.len() * REPLAY_BROKEN_PER_10K {
            let v = &violations[0];
            failed.push(format!(
                "{name} {}: {} frames, first {} at frame {} ({})",
                scenario.class(),
                frames.len(),
                v.invariant,
                v.frame,
                v.detail
            ));
        }
    }
    failed
}

/// Replays every trace in the folder `PACING_TRACES` (`tools/pacing_traces.py` writes them).
///
/// A trace's clock is the cabinet's its frames keep: 119.982 Hz where
/// most take under 12 ms, 60 Hz otherwise.
#[test]
#[ignore = "needs a folder of recorded traces"]
fn played_traces_keep_pace() {
    let folder = std::env::var("PACING_TRACES").expect("PACING_TRACES names a folder");
    let mut failed = Vec::new();
    for entry in std::fs::read_dir(folder).expect("a folder") {
        let path = entry.expect("an entry").path();
        let text = std::fs::read_to_string(&path).expect("a trace");
        let work = recorded_work(&text);
        // A frame's length is its work and its wait in `Present`, the second column.
        let mut lengths: Vec<u64> = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(',');
                let work = fields.next()?.parse::<u64>().ok()?;
                Some((work + fields.next()?.parse::<u64>().ok()?) * 1000)
            })
            .collect();
        lengths.sort_unstable();
        let clock = if lengths[lengths.len() / 2] < 12 * MS {
            ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period")
        } else {
            ClockPeriod::from_hz(60, 1).expect("a rate")
        };
        let name = path
            .file_stem()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        failed.extend(replay_on_every_display(&name, clock, &work));
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Replays one played game on one display alone: `PLAY_GAME` and `PLAY_DISPLAY`, by index.
#[test]
#[ignore = "survey: run by hand"]
fn played_one() {
    let (_, clock, trace) = played()[usize::try_from(env_or("PLAY_GAME", 0)).expect("small")];
    let display = replay_displays()[usize::try_from(env_or("PLAY_DISPLAY", 0)).expect("small")];
    let scenario = replay(clock, display, recorded_work(trace));
    let run = sim::run(&scenario);
    for v in sim::check(&scenario, &run) {
        eprintln!(
            "violated: {} at frame {} ({})\n{}",
            v.invariant,
            v.frame,
            v.detail,
            sim::frames_around(&run, &scenario, v.frame)
        );
    }
}

/// A window the compositor takes over mid-play for a few seconds comes back to its slots.
///
/// A system dialog over it takes the latency from a direct panel's to most
/// of a refresh or more; once it is gone the frames are back on their
/// slots, at every phase of the display against the clock, at 120 and 60 Hz.
#[test]
fn a_window_back_from_the_compositor_keeps_pace() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..8 {
            for latency_ns in [9 * MS, 18 * MS, 25 * MS] {
                let mut scenario = at_rate(clock, display, phase, 0);
                scenario.latency_ns = 50_000;
                // Past a drift cycle of 119.982 Hz on 120 Hz, as a game is
                // by the time it is played: its frames have taken every
                // phase, and the soonest one shown bounds the latency.
                scenario.frames = 9000;
                scenario.disturbances = vec![Disturbance {
                    frame: 7000,
                    kind: Kind::Composite {
                        latency_ns,
                        frames: 400,
                    },
                }];
                assert_paced(&scenario);
            }
        }
    }
}

/// A refresh the display loses leaves a queue the pacer finds and empties.
///
/// A notification sends the window to the compositor and the frames
/// behind it are a refresh late, at 120 and 60 Hz.
#[test]
fn a_lost_refresh_is_recovered() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..8 {
            let mut scenario = at_rate(clock, display, phase, 0);
            scenario.latency_ns = 50_000;
            scenario.frames = 3000;
            scenario.disturbances = [600, 1400, 1401, 2200]
                .into_iter()
                .map(|frame| Disturbance {
                    frame,
                    kind: Kind::LostRefresh,
                })
                .collect();
            assert_paced(&scenario);
        }
    }
}

/// A compositor whose latency varies by 2.5 ms keeps frames on pace at every phase.
///
/// Frames whose time falls close to a refresh make it now and then and
/// miss it now and then, each miss queuing those behind it. The pacer
/// learns the latency varies and hands those frames the refresh after:
/// a few drops a phase while it learns, not one every few frames, at 120
/// and 60 Hz.
#[test]
fn frames_close_to_a_refresh_keep_pace_on_a_varying_compositor() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..32 {
            let mut scenario = at_rate(clock, display, 0, 0);
            scenario.display = Display::Fixed {
                period: display,
                phase_ns: display.whole_ns() * phase / 32,
            };
            scenario.latency_ns = 50_000;
            scenario.latency_jitter_ns = MS * 5 / 2;
            scenario.frames = 3000;
            assert_paced_but(&scenario, |v| {
                [sim::NOT_SHOWN, sim::OFF_SLOT, sim::CADENCE].contains(&v.invariant)
            });
            let run = sim::run(&scenario);
            let dropped = run
                .frames
                .iter()
                .skip(usize::try_from(sim::WARMUP).expect("small"))
                .filter(|f| matches!(f.fate, sim::Fate::Dropped(_)))
                .count();
            assert!(
                dropped <= 6,
                "phase {phase}/32: {dropped} frames dropped\n{}",
                scenario.summary()
            );
        }
    }
}

/// A load on a compositor whose latency varies keeps what the pacer learned of the variance.
///
/// The frames the load holds miss their refreshes by far more than the
/// latency varies; after it, frames close to a refresh are handed the
/// later one at once, not after seconds of drops while it is learned again,
/// at 120 and 60 Hz.
#[test]
fn a_load_on_a_varying_compositor_keeps_what_was_learned() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..32 {
            let mut scenario = at_rate(clock, display, 0, 0);
            scenario.display = Display::Fixed {
                period: display,
                phase_ns: display.whole_ns() * phase / 32,
            };
            scenario.latency_ns = 50_000;
            scenario.latency_jitter_ns = MS * 13 / 10;
            scenario.frames = 3000;
            scenario.disturbances = vec![Disturbance {
                frame: 1500,
                kind: Kind::Stall { ms: 1500 },
            }];
            let run = sim::run(&scenario);
            let dropped = run
                .frames
                .iter()
                .skip(1500 + 60)
                .filter(|f| matches!(f.fate, sim::Fate::Dropped(_)))
                .count();
            assert!(
                dropped <= 2,
                "phase {phase}/32: {dropped} frames dropped after the load\n{}",
                scenario.summary()
            );
        }
    }
}

/// A compositor that holds the window for long costs a few frames, not a share of them.
///
/// A compositor that adds a few milliseconds to the latency puts frames
/// whose time is close to a refresh on the refresh after it. The latency
/// is learned grown, and the queue tests that find no queue each wait
/// twice as long for the next, up to a cap: two minutes of it at 60 Hz
/// cost a handful of frames a phase, not one in three; at 120 and 60 Hz.
#[test]
fn queue_tests_under_a_long_composite_back_off() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..8 {
            for latency_ns in [2 * MS, 4 * MS, 6 * MS] {
                let mut scenario = at_rate(clock, display, phase, 0);
                scenario.latency_ns = 50_000;
                scenario.frames = 9000;
                scenario.disturbances = vec![Disturbance {
                    frame: 1000,
                    kind: Kind::Composite {
                        latency_ns,
                        frames: 7900,
                    },
                }];
                let run = sim::run(&scenario);
                let dropped = run
                    .frames
                    .iter()
                    .skip(1000)
                    .filter(|f| matches!(f.fate, sim::Fate::Dropped(_)))
                    .count();
                assert!(
                    dropped <= 24,
                    "phase {phase}/8, {latency_ns} ns: {dropped} frames dropped under the compositor\n{}",
                    scenario.summary()
                );
            }
        }
    }
}

/// Frames of a clock drifting across a refresh's edge on a compositor late now and then.
///
/// A Mac compositor hands most frames on within a fraction of a
/// millisecond and a few up to a millisecond late; frames whose time the
/// clock's drift carries to a refresh's edge make it and miss it in turn.
/// The pacer learns the variance and hands them the later refresh: a few
/// drops at the crossing, not a second of every other frame dropped, at
/// 120 and 60 Hz.
#[test]
fn a_drift_across_a_refresh_on_a_compositor_late_now_and_then_keeps_pace() {
    for (clock, display) in at_the_display_rate() {
        for phase in 0..8 {
            let mut scenario = at_rate(clock, display, 0, 0);
            scenario.display = Display::Fixed {
                period: display,
                phase_ns: display.whole_ns() * phase / 8,
            };
            scenario.latency_jitter_ns = MS;
            scenario.latency_jitter_permille = 20;
            scenario.frames = 9000;
            let run = sim::run(&scenario);
            let dropped = run
                .frames
                .iter()
                .skip(usize::try_from(sim::WARMUP).expect("small"))
                .filter(|f| matches!(f.fate, sim::Fate::Dropped(_)))
                .count();
            assert!(
                dropped <= 4,
                "phase {phase}/8: {dropped} frames dropped\n{}",
                scenario.summary()
            );
        }
    }
}

/// A frame on a panel of ticks is handed a time mid-way through the tick before its target.
///
/// A time on a tick is shown on it or the next as the frame happens to land,
/// and frames alternate 3 and 5 ticks apart; one just past the tick before
/// is shown on that one, as the panel takes a frame due a hair after a tick.
#[test]
fn a_frame_on_ticks_is_handed_a_time_mid_way_through_the_tick_before() {
    let tick = sim::PROMOTION_TICK_NS;
    let ticks = super::ticks::Ticks::new(tick, 1_000 * tick);
    for own in (0..2 * tick).step_by(97_013).map(|k| 1_010 * tick + k) {
        let target = ticks.target(own, 0);
        let request = ticks.request(target);
        assert!(request >= own, "{own}: time {request} before its own");
        assert!(
            request.abs_diff(target - tick / 2) <= 1,
            "{own}: time {request} for the tick at {target}"
        );
    }
}

/// A clock drifting against the ticks moves its frames a tick once a wrap, not back and forth.
#[test]
fn drifting_frames_change_tick_once_a_wrap() {
    let tick = sim::PROMOTION_TICK_NS;
    let drift = 3_000;
    let first = 1_000 * tick;
    let mut ticks = super::ticks::Ticks::new(tick, first);
    let mut changes = 0;
    let mut last_lead: Option<u64> = None;
    let frames = 5_000;
    for n in 0..frames {
        let own = first + n * (4 * tick + drift);
        let target = ticks.target(own, 0);
        ticks.keep(own, target);
        let lead = target - own;
        if let Some(last) = last_lead
            && last.abs_diff(lead) > tick / 2
        {
            // Frames coming later against the ticks take the next tick.
            assert!(lead > last, "frame {n}: lead {last} -> {lead}");
            changes += 1;
        }
        last_lead = Some(lead);
    }
    let wraps = (frames * drift).div_ceil(tick);
    assert!(changes <= wraps, "{changes} tick changes for {wraps} wraps");
    assert!(
        changes + 1 >= wraps,
        "{changes} tick changes for {wraps} wraps"
    );
}

/// The ticks' phase follows the reports a little at a time and ignores one off its ticks.
#[test]
fn the_ticks_phase_follows_reports() {
    let tick = sim::PROMOTION_TICK_NS;
    let start = 1_000 * tick;
    let mut ticks = super::ticks::Ticks::new(tick, start);
    for k in 1..200 {
        ticks.observe(start + k * tick + 80_000);
    }
    assert!(
        ticks
            .up(start + 300 * tick)
            .abs_diff(start + 300 * tick + 80_000)
            < 2_000
    );
    // Half a tick off: not a tick, and the phase stays.
    ticks.observe(start + 400 * tick + tick / 2);
    assert!(
        ticks
            .up(start + 300 * tick)
            .abs_diff(start + 300 * tick + 80_000)
            < 2_000
    );
}

/// A 120 Hz clock on a 60 Hz display misses no refresh as it drifts across one.
///
/// Two frames come each refresh, and the newer shown. At each wrap the drift
/// carries the newer one's time past the refresh it made, and the older one
/// of the pair takes it: half a refresh more latency, no refresh without a
/// frame. Frames are aimed half a refresh before their refresh, so a latency
/// the pacer has not learned costs a frame or two as it resyncs at the start,
/// and none after; two wraps in 133 s, at latencies from 0.5 to 17 ms, some
/// frames up to 4 ms later still.
#[test]
fn a_120_hz_clock_on_a_60_hz_display_misses_no_refresh_at_a_wrap() {
    let clock = ClockPeriod::from_ns(CLOCK_120_NS, 1).expect("a period");
    let display = ClockPeriod::from_hz(60, 1).expect("a rate");
    let mut failed = Vec::new();
    for latency in [
        500_000, 2_000_000, 4_000_000, 8_000_000, 12_000_000, 17_000_000,
    ] {
        for (jitter, permille) in [(0, 0), (2_000_000, 300), (4_000_000, 100)] {
            let mut scenario = at_rate(clock, display, 0, 0);
            scenario.frames = 16_000;
            scenario.latency_ns = latency;
            scenario.latency_jitter_ns = jitter;
            scenario.latency_jitter_permille = permille;
            let run = sim::run(&scenario);
            let shown: Vec<(usize, u64)> = run
                .frames
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.shown_ns().map(|t| (i, t)))
                .collect();
            // (After the first 5 s, and before the last frame, which waits for none.)
            let missed: Vec<usize> = shown
                .windows(2)
                .filter(|w| w[1].1 - w[0].1 > display.whole_ns() * 3 / 2)
                .map(|w| w[1].0)
                .filter(|&n| n > 600 && n + 1 < run.frames.len())
                .collect();
            if !missed.is_empty() {
                failed.push(format!(
                    "latency {latency} jitter {jitter}: refreshes missed before {missed:?}"
                ));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A `ProMotion` panel that judders a 60 Hz game's frames adds no latency the pacer chose.
///
/// macOS keeps three and five ticks between such a panel's refreshes in
/// turn, so every other frame is shown a tick late however early it comes.
/// No time handed earlier changes that: the pacer keeps its frames where
/// they were, at most a tick of aim and the tick the panel adds past their
/// time and latency.
#[test]
fn a_juddering_promotion_panel_adds_no_latency() {
    let tick = sim::PROMOTION_TICK_NS;
    for latency in [100_000, MS, 2 * MS] {
        let clock = ClockPeriod::from_hz(60, 1).expect("a rate");
        let mut scenario = at_rate(clock, clock, 0, 0);
        scenario.display = Display::ProMotion {
            phase_ns: 0,
            told_ticks: 2,
            judder: true,
        };
        scenario.latency_ns = latency;
        scenario.frames = 3000;
        let run = sim::run(&scenario);
        let mut late: Vec<u64> = run
            .frames
            .iter()
            .skip(usize::try_from(sim::WARMUP).expect("small"))
            .filter_map(|f| {
                f.shown_ns()
                    .map(|s| s.saturating_sub(f.ideal_ns() + latency))
            })
            .collect();
        late.sort_unstable();
        let worst = late[late.len() * 99 / 100];
        assert!(
            worst <= 2 * tick + 100_000,
            "latency {latency}: p99 {worst} ns past each frame's time and latency (at most {} ns)",
            2 * tick + 100_000
        );
    }
}
