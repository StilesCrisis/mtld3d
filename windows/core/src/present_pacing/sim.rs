//! A torture simulator for the pacer: a game, a GPU, the presenter thread and a display.
//!
//! The game's `Present` returns as the real [`TickClock`] says, the
//! presenter's choices are the real [`PresentPacer`]'s, and everything else
//! is a model, deterministic from a seed. Each run ends with [`check`], the
//! oracle, which names the first invariant a run breaks.
//!
//! The models, all times in host-clock nanoseconds:
//!
//! * **Game.** Each frame wakes when its last `Present` returned, plus a
//!   sleep jitter of up to half a millisecond, works for a share of the clock
//!   period plus up to 15 % more, and calls `Present`, which takes a tick of
//!   the clock with `queue_frames` frames allowed queued. A hitch adds whole
//!   ticks and most of another to one frame; a load stall adds seconds; a slow
//!   stretch makes frames take longer than the period.
//! * **Submit and GPU.** A frame reaches the presenter's queue up to a
//!   millisecond after its `Present`, in order. Its GPU work runs after the
//!   frame before's, for a base time plus up to half as much again; a late
//!   stretch adds enough to finish past the headroom. The present's own GPU
//!   work takes [`PRESENT_GPU_NS`] after both the commit and the frame's work.
//! * **Copy ring.** A fifth frame waiting drops the oldest, as the
//!   presenter's copy finds every one of its four slots read by a frame still
//!   waiting.
//! * **Presenter thread.** It waits for a frame, asks the pacer whether the
//!   late queue drops it, takes a drawable, asks the pacer for the frame to
//!   present, and commits it. Each wake from a wait costs a latency of its
//!   own. Three drawables: one is free again once a later frame replaces its
//!   frame on screen, or, for a frame never shown, once its refresh passes.
//!   A present completes on the GPU when its work is done, and not before
//!   the display has shown the frame ahead of it in the display's queue: a
//!   present waits about a refresh only while another waits for the display.
//! * **Display.** A frame is shown on the first refresh at or after its time
//!   (or when its present is done, if later) plus a compositor latency, one
//!   frame a refresh, in order (`presentDrawable:atTime:`). A fixed rate is a
//!   rational period at a random phase, so its drift against the clock is
//!   real. An adaptive panel held at a rate is a fixed one whose refreshes
//!   each land up to a jitter off the grid. A free adaptive panel starts a
//!   refresh for a frame at once, no sooner than its shortest interval after
//!   the last refresh; with no frame for its longest interval it repeats the
//!   last one, which starts the shortest interval again. The presenter is
//!   told the fixed period, or the free panel's shortest interval.
//! * **Presented handler.** It runs half a millisecond after the refresh,
//!   and reports the refresh's time give or take a jitter, or 0 for a
//!   drawable never shown, which takes no refresh.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    fmt::Write as _,
};

use mtld3d_shared::frame_metadata::PresentSchedule;

use super::{ClockSchedule, Dropped, PresentPacer, WaitingFrames, Watch, headroom_for};
use crate::present_clock::{ClockCounts, ClockPeriod, TickClock, rate_label};

/// Frames at the start no invariant judges: the clock's first ticks are taken at once.
pub const WARMUP: u32 = 30;

/// Frames after a disturbance in which pacing may still be off: then every frame is on its slot.
///
/// A hitch's catch-up frames are themselves disturbed, so the count starts
/// once the game is on its ticks again. The late queue needs two frames shown
/// to confirm a queue that deepened, and their presented handlers run a
/// refresh or so later, while up to three frames are already committed
/// behind them: 2 + 1 + 3 = 6 frames before the drop, and one more to show
/// the result. Ten leaves room for a second queue a burst left.
pub const K: u32 = 10;

/// The present's own GPU work: the copy into the drawable.
const PRESENT_GPU_NS: u64 = 300_000;

/// A presenter iteration that commits nothing.
const OP_NS: u64 = 30_000;

/// A presenter iteration that commits a frame.
const COMMIT_NS: u64 = 150_000;

/// `nextDrawable` when a drawable is free.
const DRAWABLE_NS: u64 = 20_000;

/// From a refresh to its presented handler running.
const HANDLER_NS: u64 = 500_000;

/// The drawables a layer hands out.
const DRAWABLES: usize = 3;

/// The slots of the presenter's copy ring: a frame more than this waiting drops the oldest.
const COPY_SLOTS: usize = 4;

/// When the game's first frame comes.
const START_NS: u64 = 1_000_000_000;

/// When the display's refreshes begin, before its phase.
const DISPLAY_START_NS: u64 = 500_000_000;

/// The streams of the counter-based generator.
const WAKE: u64 = 1;
const CPU: u64 = 2;
const SUBMIT: u64 = 3;
const GPU: u64 = 4;
const PRESENTER: u64 = 5;
const HELD: u64 = 6;
const SHOWN: u64 = 7;

/// A display, as Core Animation shows a layer's frames on it.
#[derive(Clone, Copy, Debug)]
pub enum Display {
    /// A fixed rate; the first refresh comes `phase_ns` after the display starts.
    Fixed { period: ClockPeriod, phase_ns: u64 },
    /// An adaptive panel held at a rate: each refresh lands up to `jitter_ns` off the grid.
    Held {
        period: ClockPeriod,
        phase_ns: u64,
        jitter_ns: u64,
    },
    /// An adaptive panel free to start a refresh between `min_ns` and `max_ns` after the last.
    Free { min_ns: u64, max_ns: u64 },
}

/// Something that throws the game, the GPU, the presenter or the display off its steady pace.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// One frame takes `ticks` ticks and 87 % of another longer.
    Hitch { ticks: u32 },
    /// One frame takes `ms` milliseconds longer: a load.
    Stall { ms: u32 },
    /// `frames` frames take `permille` thousandths of the period each.
    Slow { frames: u32, permille: u32 },
    /// `frames` frames' GPU work takes `extra_ns` longer.
    GpuLate { frames: u32, extra_ns: u64 },
    /// The frame's drawable is reported never shown.
    NeverShown,
    /// The presenter wakes `ns` late once, at the frame's arrival.
    WakeSpike { ns: u64 },
}

/// A disturbance at a frame.
#[derive(Clone, Copy, Debug)]
pub struct Disturbance {
    pub frame: u32,
    pub kind: Kind,
}

/// One run: the clock, the display, the game's and the machine's parameters, and what goes wrong.
#[derive(Debug)]
pub struct Scenario {
    pub seed: u64,
    pub clock: ClockPeriod,
    pub display: Display,
    pub queue_frames: u32,
    /// From a frame's time to the first refresh that can show it.
    pub latency_ns: u64,
    pub frames: u32,
    /// The game's work a frame, in thousandths of the clock period, before its jitter.
    pub cpu_permille: u32,
    /// A frame's GPU work, before its jitter.
    pub gpu_ns: u64,
    /// The presenter's wake latency, before its jitter.
    pub wake_ns: u64,
    /// How far `presentedTime` strays from the refresh, either way.
    pub shown_jitter_ns: u64,
    pub disturbances: Vec<Disturbance>,
}

/// What became of a frame.
#[derive(Debug)]
pub enum Fate {
    /// Never decided: the run ended first.
    Lost,
    /// Shown on refresh `refresh` (a count, on a free panel) at `at_ns`.
    Shown { refresh: u64, at_ns: u64 },
    /// Committed, and reported never shown.
    NeverShown,
    /// Dropped by the pacer.
    Dropped(Dropped),
    /// Dropped by the copy ring.
    GaveWaySlot,
}

/// One frame of a run.
#[derive(Debug)]
pub struct Frame {
    pub seq: u64,
    pub wire: PresentSchedule,
    /// Its schedule as the pacer last left it.
    pub schedule: ClockSchedule,
    /// When it reached the presenter's queue.
    pub push_ns: u64,
    /// When its GPU work is done.
    pub gpu_done_ns: u64,
    /// When the presenter committed it (0: never).
    pub commit_ns: u64,
    /// It is part of a disturbance: no invariant holds it to its slot.
    pub disturbed: bool,
    pub fate: Fate,
}

impl Frame {
    /// Whether its time is its own tick's: its `Present` was on time.
    #[must_use]
    pub const fn on_tick(&self) -> bool {
        self.schedule.at_ns == self.wire.tick_ns + headroom_for(&self.wire)
    }

    /// The time it was shown, if it was.
    #[must_use]
    pub const fn shown_ns(&self) -> Option<u64> {
        match self.fate {
            Fate::Shown { at_ns, .. } => Some(at_ns),
            _ => None,
        }
    }

    /// Whether the pacer or the copy ring dropped it.
    #[must_use]
    pub const fn dropped(&self) -> bool {
        matches!(self.fate, Fate::Dropped(_) | Fate::GaveWaySlot)
    }
}

/// An invariant a run broke, at a frame.
#[derive(Debug)]
pub struct Violation {
    pub invariant: &'static str,
    /// The frame's index in the run.
    pub frame: usize,
    /// Another frame it concerns: the newer frame that was due.
    pub other: usize,
    /// How far after its slot the frame was shown.
    pub late_ns: u64,
    pub detail: String,
}

impl Violation {
    /// A violation of `invariant` at frame `frame`, with nothing more to say.
    const fn at(invariant: &'static str, frame: usize) -> Self {
        Self {
            invariant,
            frame,
            other: 0,
            late_ns: 0,
            detail: String::new(),
        }
    }
}

/// A run's frames and its display.
pub struct Run {
    pub frames: Vec<Frame>,
    screen: Screen,
}

/// A permuted congruential generator: the scenarios' source of choices.
pub struct Pcg(u64);

impl Pcg {
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self(seed ^ 0x853c_49e6_748f_ea9b)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let x = self.0;
        let rot = u32::try_from(x >> 59).expect("five bits");
        ((x ^ (x >> 18)) >> 27).rotate_right(rot)
    }

    /// A number in `lo..hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo)
    }

    /// One of `items`.
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        let len = u64::try_from(items.len()).expect("small");
        let index = usize::try_from(self.range(0, len)).expect("small");
        items[index]
    }
}

/// A number in `lo..hi` drawn for `index` of `stream`, the same however the run goes.
const fn uniform(seed: u64, stream: u64, index: u64, lo: u64, hi: u64) -> u64 {
    if hi <= lo {
        return lo;
    }
    let mut z = seed
        .wrapping_add(stream.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .wrapping_add(index.wrapping_mul(0xbf58_476d_1ce4_e5b9));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    lo + z % (hi - lo)
}

/// The clock rates scenarios draw from: 30, 59.94, 60, 119.982 and 120 Hz.
#[must_use]
pub fn clocks() -> [ClockPeriod; 5] {
    [
        ClockPeriod::from_hz(30, 1).expect("a rate"),
        ClockPeriod::from_hz(60_000, 1001).expect("a rate"),
        ClockPeriod::from_hz(60, 1).expect("a rate"),
        ClockPeriod::from_ns(8_334_570, 1).expect("a period"),
        ClockPeriod::from_hz(120, 1).expect("a rate"),
    ]
}

/// The fixed display rates scenarios draw from: 59.94, 60, 119.9994, 120, 144, 165 and 240 Hz.
#[must_use]
pub fn display_rates() -> [ClockPeriod; 7] {
    [
        ClockPeriod::from_hz(60_000, 1001).expect("a rate"),
        ClockPeriod::from_hz(60, 1).expect("a rate"),
        ClockPeriod::from_hz(1_199_994, 10_000).expect("a rate"),
        ClockPeriod::from_hz(120, 1).expect("a rate"),
        ClockPeriod::from_hz(144, 1).expect("a rate"),
        ClockPeriod::from_hz(165, 1).expect("a rate"),
        ClockPeriod::from_hz(240, 1).expect("a rate"),
    ]
}

impl Scenario {
    /// A scenario of `frames` frames drawn from `seed`; `disturbed` adds disturbances.
    #[must_use]
    pub fn generate(seed: u64, frames: u32, disturbed: bool) -> Self {
        let mut rng = Pcg::new(seed);
        let clock = rng.pick(&clocks());
        let display = match rng.range(0, 10) {
            0..=6 => {
                let period = rng.pick(&display_rates());
                Display::Fixed {
                    period,
                    phase_ns: rng.range(0, period.whole_ns()),
                }
            }
            7 => {
                let period = ClockPeriod::from_hz(120, 1).expect("a rate");
                Display::Held {
                    period,
                    phase_ns: rng.range(0, period.whole_ns()),
                    jitter_ns: rng.range(10_000, 100_000),
                }
            }
            8 => Display::Free {
                min_ns: 8_333_333,
                max_ns: 41_666_666,
            },
            _ => Display::Free {
                min_ns: 6_944_444,
                max_ns: 20_833_333,
            },
        };
        let mut scenario = Self {
            seed,
            clock,
            display,
            queue_frames: u32::try_from(rng.range(1, 4)).expect("small"),
            latency_ns: rng.range(1_500_000, 5_000_000),
            frames,
            cpu_permille: u32::try_from(rng.range(200, 600)).expect("small"),
            gpu_ns: rng.range(800_000, 4_000_000),
            wake_ns: rng.range(20_000, 300_000),
            shown_jitter_ns: rng.range(0, 150_000),
            disturbances: Vec::new(),
        };
        if disturbed && frames > WARMUP + 2 * K {
            let count = rng.range(1, 2 + u64::from(frames) / 600);
            for _ in 0..count {
                let frame = u32::try_from(rng.range(u64::from(WARMUP + K), u64::from(frames)))
                    .expect("a frame");
                let kind = match rng.range(0, 6) {
                    0 => Kind::Hitch {
                        ticks: u32::try_from(rng.range(1, 11)).expect("small"),
                    },
                    1 => Kind::Stall {
                        ms: u32::try_from(rng.range(1_000, 3_000)).expect("small"),
                    },
                    2 => Kind::Slow {
                        frames: u32::try_from(rng.range(5, 120)).expect("small"),
                        permille: u32::try_from(rng.range(1_050, 1_600)).expect("small"),
                    },
                    3 => Kind::GpuLate {
                        frames: u32::try_from(rng.range(1, 20)).expect("small"),
                        extra_ns: rng.range(3_000_000, 12_000_000),
                    },
                    4 => Kind::NeverShown,
                    _ => Kind::WakeSpike {
                        ns: rng.range(2_000_000, 30_000_000),
                    },
                };
                scenario.disturbances.push(Disturbance { frame, kind });
            }
            scenario.disturbances.sort_by_key(|d| d.frame);
        }
        scenario
    }

    /// This scenario with `frames` frames and only `disturbances`.
    #[must_use]
    pub fn with(&self, frames: u32, disturbances: Vec<Disturbance>) -> Self {
        Self {
            frames,
            disturbances,
            ..*self
        }
    }

    /// The clock and the kind of display, to group failures by.
    #[must_use]
    pub fn class(&self) -> String {
        let display = match self.display {
            Display::Fixed { period, .. } => format!("fixed {}", rate_label(period)),
            Display::Held { period, .. } => format!("held {}", rate_label(period)),
            Display::Free { min_ns, .. } => format!("free from {} us", min_ns / 1000),
        };
        format!(
            "{} on {display}{}",
            rate_label(self.clock),
            if self.disturbances.is_empty() {
                ", steady"
            } else {
                ""
            }
        )
    }

    /// One line naming the clock, the display and the game.
    #[must_use]
    pub fn summary(&self) -> String {
        let display = match self.display {
            Display::Fixed { period, phase_ns } => {
                format!("fixed {} phase {phase_ns} ns", rate_label(period))
            }
            Display::Held {
                period,
                phase_ns,
                jitter_ns,
            } => format!(
                "adaptive held at {} phase {phase_ns} ns jitter {jitter_ns} ns",
                rate_label(period)
            ),
            Display::Free { min_ns, max_ns } => {
                format!("adaptive free {min_ns}..{max_ns} ns")
            }
        };
        format!(
            "seed {:#x}: clock {} on {display}, queue {}, latency {} us, {} frames, cpu {} \
             permille, gpu {} us, wake {} us, shown jitter {} us, disturbances {:?}",
            self.seed,
            rate_label(self.clock),
            self.queue_frames,
            self.latency_ns / 1000,
            self.frames,
            self.cpu_permille,
            self.gpu_ns / 1000,
            self.wake_ns / 1000,
            self.shown_jitter_ns / 1000,
            self.disturbances,
        )
    }

    /// The disturbances at frame `n`.
    fn at(&self, n: u32) -> impl Iterator<Item = Kind> + '_ {
        self.disturbances
            .iter()
            .filter(move |d| d.frame == n)
            .map(|d| d.kind)
    }

    /// Whether frame `n` is inside a stretch `kind` describes from `from`.
    const fn covers(kind: Kind, from: u32, n: u32) -> bool {
        match kind {
            Kind::Slow { frames, .. } | Kind::GpuLate { frames, .. } => {
                n >= from && n < from + frames
            }
            _ => n == from,
        }
    }
}

/// The display: where its refreshes fall and which it has shown.
struct Screen {
    display: Display,
    seed: u64,
    /// The last refresh that showed a frame: its number and time.
    last: Option<(u64, u64)>,
}

impl Screen {
    /// The refresh the presenter is told of.
    const fn refresh_ns(&self) -> u64 {
        match self.display {
            Display::Fixed { period, .. } | Display::Held { period, .. } => period.whole_ns(),
            Display::Free { min_ns, .. } => min_ns,
        }
    }

    /// When refresh `m` of a fixed or held display falls.
    fn refresh_time(&self, m: u64) -> u64 {
        match self.display {
            Display::Fixed { period, phase_ns } => period.tick(DISPLAY_START_NS + phase_ns, m),
            Display::Held {
                period,
                phase_ns,
                jitter_ns,
            } => {
                period.tick(DISPLAY_START_NS + phase_ns, m) - jitter_ns
                    + uniform(self.seed, HELD, m, 0, 2 * jitter_ns)
            }
            Display::Free { .. } => unreachable!("a free panel has no grid"),
        }
    }

    /// The first refresh of a fixed or held display at or after `t`: its number and time.
    fn first_at(&self, t: u64) -> (u64, u64) {
        let (period, start, jitter) = match self.display {
            Display::Fixed { period, phase_ns } => (period, DISPLAY_START_NS + phase_ns, 0),
            Display::Held {
                period,
                phase_ns,
                jitter_ns,
            } => (period, DISPLAY_START_NS + phase_ns, jitter_ns),
            Display::Free { .. } => unreachable!("a free panel has no grid"),
        };
        let mut m = period
            .ticks_in(t.saturating_sub(start + jitter))
            .saturating_sub(1);
        while self.refresh_time(m) < t {
            m += 1;
        }
        (m, self.refresh_time(m))
    }

    /// The refresh that shows a frame no sooner than `earliest`; `take` marks it shown.
    fn show(&mut self, earliest: u64, take: bool) -> (u64, u64) {
        let shown = if let Display::Free { min_ns, max_ns } = self.display {
            match self.last {
                None => (0, earliest),
                Some((count, last)) => {
                    let mut refresh = last;
                    while refresh + max_ns < earliest {
                        refresh += max_ns;
                    }
                    (count + 1, earliest.max(refresh + min_ns))
                }
            }
        } else {
            let (mut m, _) = self.first_at(earliest);
            if let Some((last, _)) = self.last {
                m = m.max(last + 1);
            }
            (m, self.refresh_time(m))
        };
        if take {
            self.last = Some(shown);
        }
        shown
    }

    /// The time a frame due at `at_ns` is shown with nothing ahead of it: its slot.
    fn slot(&self, at_ns: u64, latency_ns: u64) -> u64 {
        match self.display {
            Display::Free { .. } => at_ns + latency_ns,
            _ => self.first_at(at_ns + latency_ns).1,
        }
    }

    /// Whether a held panel's jitter can put a refresh on either side of `frame`'s time.
    fn near_edge(&self, frame: &Frame, latency_ns: u64) -> bool {
        let Display::Held {
            period,
            phase_ns,
            jitter_ns,
        } = self.display
        else {
            return false;
        };
        let t = frame.schedule.at_ns + latency_ns;
        let start = DISPLAY_START_NS + phase_ns;
        let m = period.ticks_in(t.saturating_sub(start));
        [m, m + 1]
            .iter()
            .any(|&k| period.tick(start, k).abs_diff(t) <= 2 * jitter_ns)
    }

    /// The display's longest refresh: a fixed one's, or a held one's with its jitter both ways.
    const fn longest_ns(&self) -> u64 {
        match self.display {
            Display::Fixed { period, .. } => period.whole_ns() + 1,
            Display::Held {
                period, jitter_ns, ..
            } => period.whole_ns() + 1 + 2 * jitter_ns,
            Display::Free { min_ns, .. } => min_ns,
        }
    }
}

/// The frames waiting for the simulated presenter.
struct Queue<'a> {
    pending: &'a mut VecDeque<usize>,
    frames: &'a mut [Frame],
}

impl WaitingFrames for Queue<'_> {
    fn count(&self) -> usize {
        self.pending.len()
    }

    fn frame(&self, index: usize) -> (u64, ClockSchedule) {
        let frame = &self.frames[self.pending[index]];
        (frame.seq, frame.schedule)
    }

    fn retime(&mut self, index: usize, schedule: ClockSchedule) {
        self.frames[self.pending[index]].schedule = schedule;
    }

    fn drop_frame(&mut self, index: usize, why: Dropped) {
        let n = self.pending.remove(index).expect("a waiting frame");
        self.frames[n].fate = Fate::Dropped(why);
    }
}

/// What a handler reports to the pacer, and when.
enum Event {
    Shown { watch: Watch, shown_ns: u64 },
    Took(u64),
}

/// The handlers still to run, in time order.
#[derive(Default)]
struct Events {
    heap: BinaryHeap<Reverse<(u64, usize)>>,
    payloads: Vec<Option<Event>>,
}

impl Events {
    fn push(&mut self, at_ns: u64, event: Event) {
        self.heap.push(Reverse((at_ns, self.payloads.len())));
        self.payloads.push(Some(event));
    }

    /// Run every handler due by `now` against `pacer`.
    fn run_until(&mut self, now: u64, pacer: &mut PresentPacer) {
        while let Some(&Reverse((at, id))) = self.heap.peek()
            && at <= now
        {
            self.heap.pop();
            match self.payloads[id].take() {
                Some(Event::Shown { watch, shown_ns }) => pacer.shown(&watch, shown_ns),
                Some(Event::Took(took)) => pacer.present_took(took),
                None => {}
            }
        }
    }
}

/// A drawable the presenter took: free once `frees_ns` has passed (`None`: on screen).
struct Drawable {
    /// The sequence of the frame it shows.
    seq: u64,
    frees_ns: Option<u64>,
}

/// The game: every frame's schedule, arrival and GPU time, which nothing downstream changes.
fn game(scenario: &Scenario) -> Vec<Frame> {
    let seed = scenario.seed;
    let period = scenario.clock;
    let period_ns = period.whole_ns();
    let mut clock = TickClock::new(period, ClockCounts::default());
    let mut release = START_NS;
    let mut push_prev = 0;
    let mut gpu_free = 0;
    let mut frames = Vec::with_capacity(usize::try_from(scenario.frames).expect("small"));
    for n in 0..scenario.frames {
        let i = u64::from(n);
        let wake = release + uniform(seed, WAKE, i, 0, 500_000);
        let mut cpu = period_ns * u64::from(scenario.cpu_permille) / 1000
            + uniform(seed, CPU, i, 0, period_ns * 15 / 100);
        let mut gpu = scenario.gpu_ns + uniform(seed, GPU, i, 0, scenario.gpu_ns / 2);
        let mut disturbed = n < WARMUP;
        for d in &scenario.disturbances {
            if !Scenario::covers(d.kind, d.frame, n) {
                continue;
            }
            disturbed = true;
            match d.kind {
                Kind::Hitch { ticks } => cpu += u64::from(ticks) * period_ns + period_ns * 87 / 100,
                Kind::Stall { ms } => cpu += u64::from(ms) * 1_000_000,
                Kind::Slow { permille, .. } => {
                    cpu = period_ns * u64::from(permille) / 1000
                        + uniform(seed, CPU, i, 0, period_ns * 15 / 100);
                }
                Kind::GpuLate { extra_ns, .. } => gpu += extra_ns,
                Kind::NeverShown | Kind::WakeSpike { .. } => {}
            }
        }
        let present = wake + cpu;
        let tick = clock.next(present, scenario.queue_frames, n);
        release = tick.release_ns;
        let wire = PresentSchedule {
            tick_ns: tick.tick_ns,
            presented_ns: tick.presented_ns,
            period_ns,
            queue_frames: scenario.queue_frames,
            reserved: 0,
        };
        let schedule = ClockSchedule::for_frame(&wire);
        let push = push_prev.max(present + uniform(seed, SUBMIT, i, 200_000, 1_000_000));
        push_prev = push;
        let gpu_done = push.max(gpu_free) + gpu;
        gpu_free = gpu_done;
        let mut frame = Frame {
            seq: i + 1,
            wire,
            schedule,
            push_ns: push,
            gpu_done_ns: gpu_done,
            commit_ns: 0,
            disturbed,
            fate: Fate::Lost,
        };
        // Late for its own tick, or not ready by its time: part of a disturbance.
        if !frame.on_tick()
            || gpu_done + PRESENT_GPU_NS > frame.schedule.at_ns
            || push + 2_000_000 > frame.schedule.at_ns
        {
            frame.disturbed = true;
        }
        frames.push(frame);
    }
    frames
}

/// Run `scenario` through the game, the pacer and the display.
#[must_use]
pub fn run(scenario: &Scenario) -> Run {
    let seed = scenario.seed;
    let mut frames = game(scenario);
    let mut screen = Screen {
        display: scenario.display,
        seed,
        last: None,
    };
    let refresh = screen.refresh_ns();
    let mut pacer = PresentPacer::new();
    let mut events = Events::default();
    let mut pending: VecDeque<usize> = VecDeque::new();
    let mut drawables: Vec<Drawable> = Vec::new();
    // The frame on screen, whose drawable a later one frees.
    let mut on_screen: Option<u64> = None;
    // The time the last frame committed is shown, while it waits for the display.
    let mut last_shown_ns = 0;
    let mut next = 0;
    let mut wakes = 0u64;
    let wake = |wakes: &mut u64| {
        *wakes += 1;
        uniform(
            seed,
            PRESENTER,
            *wakes,
            scenario.wake_ns,
            2 * scenario.wake_ns + 1,
        )
    };
    let mut pt = frames.first().map_or(0, |f| f.push_ns);
    // Admit every frame that reached the queue and run every handler due by `t`.
    let admit = |t: u64,
                 next: &mut usize,
                 pending: &mut VecDeque<usize>,
                 frames: &mut [Frame],
                 events: &mut Events,
                 pacer: &mut PresentPacer| {
        events.run_until(t, pacer);
        while *next < frames.len() && frames[*next].push_ns <= t {
            if pending.len() >= COPY_SLOTS
                && let Some(oldest) = pending.pop_front()
            {
                frames[oldest].fate = Fate::GaveWaySlot;
            }
            pending.push_back(*next);
            *next += 1;
        }
    };
    loop {
        admit(
            pt,
            &mut next,
            &mut pending,
            &mut frames,
            &mut events,
            &mut pacer,
        );
        if pending.is_empty() {
            let Some(arrival) = frames.get(next) else {
                break;
            };
            let spike: u64 = scenario
                .at(u32::try_from(next).expect("small"))
                .map(|kind| match kind {
                    Kind::WakeSpike { ns } => ns,
                    _ => 0,
                })
                .sum();
            pt = pt.max(arrival.push_ns) + wake(&mut wakes) + spike;
            continue;
        }
        if pacer.drop_for_late_queue(
            &mut Queue {
                pending: &mut pending,
                frames: &mut frames,
            },
            pt,
            refresh,
        ) {
            pt += OP_NS;
            continue;
        }
        loop {
            drawables.retain(|d| d.frees_ns.is_none_or(|at| at > pt));
            if drawables.len() < DRAWABLES {
                break;
            }
            let frees = drawables
                .iter()
                .filter_map(|d| d.frees_ns)
                .min()
                .expect("a drawable behind the one on screen frees");
            pt = frees + wake(&mut wakes);
            admit(
                pt,
                &mut next,
                &mut pending,
                &mut frames,
                &mut events,
                &mut pacer,
            );
        }
        pt += DRAWABLE_NS;
        admit(
            pt,
            &mut next,
            &mut pending,
            &mut frames,
            &mut events,
            &mut pacer,
        );
        let Some(present) = pacer.choose(
            &mut Queue {
                pending: &mut pending,
                frames: &mut frames,
            },
            pt,
            refresh,
        ) else {
            pt += OP_NS;
            continue;
        };
        let n = pending.pop_front().expect("the pacer presents the oldest");
        let frame = &mut frames[n];
        frame.commit_ns = pt;
        let ready = pt.max(frame.gpu_done_ns) + PRESENT_GPU_NS;
        let earliest = present.schedule.at_ns.max(ready) + scenario.latency_ns;
        let never = scenario
            .at(u32::try_from(n).expect("small"))
            .any(|kind| matches!(kind, Kind::NeverShown));
        let (refresh_no, shown) = screen.show(earliest, !never);
        let mut drawable = Drawable {
            seq: frame.seq,
            frees_ns: None,
        };
        if never {
            frame.fate = Fate::NeverShown;
            drawable.frees_ns = Some(shown);
        } else {
            frame.fate = Fate::Shown {
                refresh: refresh_no,
                at_ns: shown,
            };
            if let Some(d) = drawables.iter_mut().find(|d| Some(d.seq) == on_screen) {
                d.frees_ns = Some(shown);
            }
        }
        let done = ready.max(last_shown_ns);
        if !never {
            last_shown_ns = shown;
        }
        if let Some(watch) = pacer.committed(&present, refresh) {
            let reported = if never {
                0
            } else {
                shown
                    + uniform(
                        seed,
                        SHOWN,
                        present.seq,
                        0,
                        2 * scenario.shown_jitter_ns + 1,
                    )
                    - scenario.shown_jitter_ns
            };
            events.push(
                shown + HANDLER_NS,
                Event::Shown {
                    watch,
                    shown_ns: reported,
                },
            );
        }
        events.push(done, Event::Took(done - pt));
        drawables.push(drawable);
        if !never {
            on_screen = Some(present.seq);
        }
        pt += COMMIT_NS;
    }
    // A held panel's refresh jittering across a frame's time disturbs it as a hitch would.
    for f in &mut frames {
        f.disturbed |= screen.near_edge(f, scenario.latency_ns);
    }
    Run { frames, screen }
}

/// The period ratio `(num, den)` of the display's rate, or `None` for a free panel.
const fn display_period(display: Display) -> Option<ClockPeriod> {
    match display {
        Display::Fixed { period, .. } | Display::Held { period, .. } => Some(period),
        Display::Free { .. } => None,
    }
}

/// Refreshes the display has in a run of `frames` frames of the clock, minus the frames.
///
/// Positive: refreshes to spare; negative: frames the display has no refresh for.
fn spare_refreshes(clock: ClockPeriod, display: ClockPeriod, frames: u32) -> i128 {
    let (cn, cd) = clock.ns_ratio();
    let (dn, dd) = display.ns_ratio();
    // Over frames * cn / cd ns, the display has (frames * cn / cd) * dd / dn refreshes.
    let span = i128::from(frames) * i128::from(cn) * i128::from(dd);
    let refreshes = span / (i128::from(cd) * i128::from(dn));
    refreshes - i128::from(frames)
}

/// The whole number of refreshes a frame of the clock lasts, if the rates fit one within 0.2 %.
fn cadence(clock: ClockPeriod, display: ClockPeriod) -> Option<u64> {
    let (cn, cd) = clock.ns_ratio();
    let (dn, dd) = display.ns_ratio();
    // clock period / display period = cn * dd / (cd * dn).
    let num = u128::from(cn) * u128::from(dd);
    let den = u128::from(cd) * u128::from(dn);
    let m = (num + den / 2) / den;
    if m == 0 {
        return None;
    }
    let diff = num.abs_diff(m * den);
    (diff * 500 <= num).then(|| u64::try_from(m).expect("small"))
}

/// Drift wraps a run of `frames` frames may show at `m` refreshes a frame: the rate difference.
fn drift_wraps(clock: ClockPeriod, display: ClockPeriod, m: u64, frames: u32) -> u64 {
    let (cn, cd) = clock.ns_ratio();
    let (dn, dd) = display.ns_ratio();
    // Refreshes over the run minus m per frame, in refreshes.
    let span = u128::from(frames) * u128::from(cn) * u128::from(dd);
    let refreshes = span / (u128::from(cd) * u128::from(dn));
    let expected = u128::from(m) * u128::from(frames);
    u64::try_from(refreshes.abs_diff(expected)).expect("small") + 2
}

/// The drops of undisturbed frames the disturbances of `scenario` account for.
///
/// A disturbed frame may be dropped at no cost; after a disturbance, the
/// frames a queue it left holds may be too.
fn disturbance_drops(scenario: &Scenario) -> u64 {
    let q = u64::from(scenario.queue_frames);
    let recovery = q + 2;
    recovery
        + scenario
            .disturbances
            .iter()
            .map(|d| match d.kind {
                Kind::Hitch { .. } | Kind::Stall { .. } | Kind::Slow { .. } => recovery,
                Kind::GpuLate { .. } | Kind::NeverShown | Kind::WakeSpike { .. } => 2,
            })
            .sum::<u64>()
}

/// Whether frame `n` and the [`K`] before it are all undisturbed: its pacing is steady.
fn steady(frames: &[Frame], n: usize) -> bool {
    n >= usize::try_from(WARMUP + K).expect("small")
        && frames[n - usize::try_from(K).expect("small")..=n]
            .iter()
            .all(|f| !f.disturbed)
}

/// Frames shown in order: one shown before its time or out of order.
pub const ORDER: &str = "order: before its time, out of order, or two on a refresh";
/// A steady frame shown on another refresh than its slot.
pub const OFF_SLOT: &str = "steady: shown off its slot";
/// A steady frame dropped on a display at least as fast as the clock, or never shown.
pub const NOT_SHOWN: &str = "steady: not shown";
/// A steady frame later to the screen than a refresh plus the compositor's latency.
pub const LATENCY: &str = "latency: over a refresh plus the compositor's";
/// At a whole multiple of the clock's rate, a steady frame held other than the period.
pub const CADENCE: &str = "cadence: a frame held other than the period";
/// A frame shown on a refresh a newer frame was ready and due for.
pub const NEWEST: &str = "newest wins: shown on a refresh a newer frame was due for";
/// More drops than the rates and the disturbances account for.
pub const BUDGET: &str = "drop budget: more drops than the rates and disturbances account for";

/// The oracle: the first violation of each invariant `run` of `scenario` breaks.
#[must_use]
pub fn check(scenario: &Scenario, run: &Run) -> Vec<Violation> {
    let frames = &run.frames;
    let screen = &run.screen;
    let latency = scenario.latency_ns;
    let longest = screen.longest_ns();
    let mut out: Vec<Violation> = Vec::new();
    let note = |out: &mut Vec<Violation>, v: Violation| {
        if !out.iter().any(|seen| seen.invariant == v.invariant) {
            out.push(v);
        }
    };
    // Order: in order, never early, never two on one refresh.
    let mut last: Option<(u64, u64)> = None;
    for (n, f) in frames.iter().enumerate() {
        if let Fate::Shown { refresh, at_ns } = f.fate {
            let out_of_order = last.is_some_and(|(r, t)| refresh <= r || at_ns <= t);
            if at_ns < f.schedule.at_ns || out_of_order {
                note(&mut out, Violation::at(ORDER, n));
            }
            last = Some((refresh, at_ns));
        }
    }
    let display_period = display_period(scenario.display);
    let at_least_as_fast = display_period.is_none_or(|d| !slower(scenario.clock, d));
    // Steady play and recovery: every steady frame on its slot, with a latency under a refresh.
    for (n, f) in frames.iter().enumerate() {
        if !steady(frames, n) {
            continue;
        }
        let slot = screen.slot(f.schedule.at_ns, latency);
        match f.fate {
            Fate::Shown { at_ns, .. } => {
                if at_ns != slot {
                    let late = at_ns.saturating_sub(slot);
                    let back = frames[n..]
                        .iter()
                        .position(|g| g.shown_ns() == Some(screen.slot(g.schedule.at_ns, latency)))
                        .unwrap_or(frames.len() - n);
                    note(
                        &mut out,
                        Violation {
                            late_ns: late,
                            detail: format!(
                                "{} us after its slot; {back} frames until one is on its slot",
                                late / 1000
                            ),
                            ..Violation::at(OFF_SLOT, n)
                        },
                    );
                }
                if at_ns - f.schedule.at_ns > latency + longest {
                    note(
                        &mut out,
                        Violation {
                            late_ns: at_ns.saturating_sub(slot),
                            ..Violation::at(LATENCY, n)
                        },
                    );
                }
            }
            Fate::Dropped(_) | Fate::GaveWaySlot if !at_least_as_fast => {}
            _ => note(
                &mut out,
                Violation {
                    detail: format!("{:?}", f.fate),
                    ..Violation::at(NOT_SHOWN, n)
                },
            ),
        }
    }
    // Cadence: at a whole multiple of the clock's rate, each steady frame lasts the period.
    if let Some(display) = display_period {
        if let Some(m) = cadence(scenario.clock, display) {
            let allowed = drift_wraps(scenario.clock, display, m, scenario.frames);
            let mut wraps = 0;
            for n in 1..frames.len() {
                if !steady(frames, n) {
                    continue;
                }
                if let (Fate::Shown { refresh: a, .. }, Fate::Shown { refresh: b, .. }) =
                    (&frames[n - 1].fate, &frames[n].fate)
                    && b - a != m
                {
                    wraps += 1;
                    if wraps > allowed {
                        note(
                            &mut out,
                            Violation {
                                detail: format!(
                                    "{} refreshes for {m}; {wraps} of {allowed} wraps",
                                    b - a
                                ),
                                ..Violation::at(CADENCE, n)
                            },
                        );
                        break;
                    }
                }
            }
        }
    } else {
        for n in 1..frames.len() {
            if !steady(frames, n) {
                continue;
            }
            if let (Some(a), Some(b)) = (frames[n - 1].shown_ns(), frames[n].shown_ns()) {
                let gap = b - a;
                let period = frames[n].schedule.at_ns - frames[n - 1].schedule.at_ns;
                if gap.abs_diff(period) > 2 {
                    note(
                        &mut out,
                        Violation {
                            detail: format!("{gap} ns for a period of {period} ns"),
                            ..Violation::at(CADENCE, n)
                        },
                    );
                    break;
                }
            }
        }
    }
    // Newest wins: no frame shown on a refresh a newer frame was ready and due for.
    'newest: for (n, f) in frames
        .iter()
        .enumerate()
        .skip(usize::try_from(WARMUP).expect("small"))
    {
        let Some(shown) = f.shown_ns() else {
            continue;
        };
        for (i, g) in frames.iter().enumerate().skip(n + 1) {
            if g.schedule.at_ns + latency > shown {
                break;
            }
            let ready = g.push_ns <= g.schedule.at_ns
                && g.gpu_done_ns + PRESENT_GPU_NS <= g.schedule.at_ns
                && !matches!(g.fate, Fate::NeverShown);
            if ready && screen.slot(g.schedule.at_ns, latency) <= shown {
                note(
                    &mut out,
                    Violation {
                        other: i,
                        detail: format!("frame #{i} was ready and due"),
                        ..Violation::at(NEWEST, n)
                    },
                );
                break 'newest;
            }
        }
    }
    // Drop budget: the rate difference and the disturbances account for every drop.
    let drops = frames
        .iter()
        .filter(|f| f.dropped() && !f.disturbed)
        .count();
    let drops = u64::try_from(drops).expect("small");
    let rate = display_period.map_or(0, |d| {
        u64::try_from((-spare_refreshes(scenario.clock, d, scenario.frames)).max(0)).expect("small")
    });
    let budget = rate + 2 + disturbance_drops(scenario);
    if drops > budget {
        let last_drop = frames
            .iter()
            .rposition(|f| f.dropped() && !f.disturbed)
            .unwrap_or(0);
        note(
            &mut out,
            Violation {
                detail: format!("{drops} drops for a budget of {budget} ({rate} by rate)"),
                ..Violation::at(BUDGET, last_drop)
            },
        );
    }
    out
}

/// Whether a display of period `display` is slower than a clock of period `clock`.
fn slower(clock: ClockPeriod, display: ClockPeriod) -> bool {
    let (cn, cd) = clock.ns_ratio();
    let (dn, dd) = display.ns_ratio();
    u128::from(dn) * u128::from(cd) > u128::from(cn) * u128::from(dd)
}

/// The known failure a violation is, if it is one: the name of the pacing problem behind it.
///
/// Each class is a problem of the pacer as extracted, found by this
/// simulator, and kept out of the suite's failures until it is fixed. The
/// tests name a minimized case of each. A violation no class claims fails.
#[must_use]
pub fn known(scenario: &Scenario, run: &Run, v: &Violation) -> Option<&'static str> {
    let frames = &run.frames;
    let refresh = run.screen.refresh_ns();
    let n = v.frame;
    let display = display_period(scenario.display);
    let at_least_as_fast = display.is_none_or(|d| !slower(scenario.clock, d));
    let one_refresh = v.late_ns.abs_diff(run.screen.refresh_ns()) <= refresh / 4;
    // The disturbed frame whose queue frame `n` is the tail of: every frame
    // back to it was shown after its slot or dropped.
    let queued_by = frames[..n].iter().enumerate().rev().find_map(|(i, f)| {
        if f.disturbed {
            return Some(Some(i));
        }
        let on_slot = f.shown_ns() == Some(run.screen.slot(f.schedule.at_ns, scenario.latency_ns));
        on_slot.then_some(None)
    });
    let queued_by = queued_by.flatten();
    let queued_by_disturbance = || queued_by.is_some();
    let recovery = if queued_by.is_some_and(|i| i < WARMUP as usize) {
        KNOWN_FIRST_QUEUE
    } else {
        KNOWN_SLOW_RECOVERY
    };
    let top_rate_free = match scenario.display {
        Display::Free { min_ns, .. } => {
            let (num, den) = scenario.clock.ns_ratio();
            u128::from(num) * 500 <= u128::from(min_ns) * u128::from(den) * 501
        }
        _ => false,
    };
    let previous_late = |by: u64| {
        n > 0
            && frames[n - 1].shown_ns().is_some_and(|shown| {
                let slot = run
                    .screen
                    .slot(frames[n - 1].schedule.at_ns, scenario.latency_ns);
                shown.saturating_sub(slot).abs_diff(by) <= refresh / 4
            })
    };
    let recovering = at_least_as_fast && queued_by_disturbance();
    match v.invariant {
        NOT_SHOWN => {
            if !matches!(frames[n].fate, Fate::Dropped(Dropped::LateQueue)) {
                return None;
            }
            let on_slot_but_late = previous_late(0)
                && frames[n - 1].shown_ns().is_some_and(|shown| {
                    // As reported: `presentedTime` and a held panel's refresh both jitter.
                    shown - frames[n - 1].schedule.at_ns > refresh / 2 * 3 - refresh / 16
                });
            if on_slot_but_late {
                return Some(KNOWN_LATE_THRESHOLD);
            }
            if top_rate_free {
                return Some(KNOWN_VRR_PHASE_DEBT);
            }
            (recovering && !previous_late(0)).then_some(recovery)
        }
        NEWEST => {
            // A frame shown after its slot in a queue takes its newer frame's refresh.
            let off_slot = frames[n].shown_ns()
                != Some(
                    run.screen
                        .slot(frames[n].schedule.at_ns, scenario.latency_ns),
                );
            if recovering && off_slot {
                return Some(recovery);
            }
            (frames[n].commit_ns < frames[v.other].schedule.at_ns).then_some(KNOWN_COMMIT_EARLY)
        }
        CADENCE | OFF_SLOT | LATENCY => {
            if top_rate_free {
                return Some(KNOWN_VRR_PHASE_DEBT);
            }
            if !at_least_as_fast {
                if queued_by_disturbance() && v.late_ns >= refresh / 4 * 3 {
                    return Some(KNOWN_SLOW_DISPLAY_QUEUE);
                }
                return one_refresh.then_some(KNOWN_DRIFT_WRAP);
            }
            (recovering && v.late_ns <= 2 * run.screen.longest_ns()).then_some(recovery)
        }
        BUDGET => {
            let surplus_drops = frames
                .iter()
                .filter(|f| matches!(f.fate, Fate::Dropped(Dropped::Surplus)))
                .count();
            if !at_least_as_fast
                && surplus_drops * 2 > frames.iter().filter(|f| f.dropped()).count()
            {
                return Some(KNOWN_SURPLUS_OVERDROP);
            }
            // Over budget by late-queue drops: the class of one of those drops.
            frames.iter().enumerate().find_map(|(i, f)| {
                let late_drop = !f.disturbed && matches!(f.fate, Fate::Dropped(Dropped::LateQueue));
                late_drop
                    .then(|| known(scenario, run, &Violation::at(NOT_SHOWN, i)))
                    .flatten()
            })
        }
        _ => None,
    }
}

/// A steady frame dropped as late when only the compositor's latency and the phase made it so.
pub const KNOWN_LATE_THRESHOLD: &str = "late threshold below the compositor's latency";
/// An older frame committed before the time of a newer one due on the refresh it lands on.
pub const KNOWN_COMMIT_EARLY: &str = "older frame committed before a newer one due on its refresh";
/// A display a little slower than the clock: the frame that loses its refresh holds the rest.
pub const KNOWN_DRIFT_WRAP: &str = "drift wrap on a display slower than the clock";
/// A display a little slower than the clock: a surplus drop each quarter refresh of drift.
pub const KNOWN_SURPLUS_OVERDROP: &str =
    "surplus drops on a display a little slower than the clock";
/// A free adaptive panel at the clock's rate keeps the delay a late frame gave it.
pub const KNOWN_VRR_PHASE_DEBT: &str = "free adaptive panel at the clock's rate keeps a delay";
/// On a display slower than the clock, a queue a disturbance left stays.
pub const KNOWN_SLOW_DISPLAY_QUEUE: &str = "queue a disturbance left on a slower display stays";
/// The queue the clock's first ticks left is not taken out within the recovery window.
pub const KNOWN_FIRST_QUEUE: &str =
    "queue the clock's first ticks left outlasts the recovery window";
/// A queue a disturbance left is not taken out within the recovery window.
pub const KNOWN_SLOW_RECOVERY: &str = "queue a disturbance left outlasts the recovery window";

/// Frame-level detail around `center`, for a failure's report.
#[must_use]
pub fn frames_around(run: &Run, scenario: &Scenario, center: usize) -> String {
    let mut out = String::new();
    let from = center.saturating_sub(12);
    let to = (center + 6).min(run.frames.len());
    let base = run.frames.get(from).map_or(0, |f| f.wire.tick_ns);
    let us = |t: u64| i128::from(t) / 1000 - i128::from(base) / 1000;
    for (n, f) in run.frames.iter().enumerate().take(to).skip(from) {
        let slot = run.screen.slot(f.schedule.at_ns, scenario.latency_ns);
        let _ = writeln!(
            out,
            "  #{n:<6} tick {:>8} presented {:>8} at {:>8} push {:>8} gpu {:>8} commit {:>8} \
             slot {:>8} {}{} {:?}",
            us(f.wire.tick_ns),
            us(f.wire.presented_ns),
            us(f.schedule.at_ns),
            us(f.push_ns),
            us(f.gpu_done_ns),
            if f.commit_ns == 0 { 0 } else { us(f.commit_ns) },
            us(slot),
            if f.disturbed { "D" } else { "-" },
            if f.on_tick() { "T" } else { "-" },
            match f.fate {
                Fate::Shown { at_ns, .. } => format!("shown {}", us(at_ns)),
                ref other => format!("{other:?}"),
            },
        );
    }
    out
}

/// A failing scenario made as small as still fails the same invariant, as the same class.
///
/// Shorter runs first: up to the violation and twice [`K`] past it, then
/// halved while that still fails; then each disturbance taken away in turn.
#[must_use]
pub fn shrink(scenario: &Scenario, violation: &Violation) -> Scenario {
    let class = known(scenario, &run(scenario), violation);
    let invariant = violation.invariant;
    let fails = |s: &Scenario| {
        let r = run(s);
        check(s, &r)
            .iter()
            .any(|v| v.invariant == invariant && known(s, &r, v) == class)
    };
    let mut best = scenario.with(scenario.frames, scenario.disturbances.clone());
    let cut = u32::try_from(violation.frame).expect("small") + 2 * K + 1;
    if cut < best.frames {
        let trial = best.with(cut, keep_before(&best.disturbances, cut));
        if fails(&trial) {
            best = trial;
        }
    }
    loop {
        let mut progress = false;
        let half = best.frames / 2;
        if half > WARMUP + 2 * K {
            let trial = best.with(half, keep_before(&best.disturbances, half));
            if fails(&trial) {
                best = trial;
                progress = true;
            }
        }
        let mut i = 0;
        while i < best.disturbances.len() {
            let mut fewer = best.disturbances.clone();
            fewer.remove(i);
            let trial = best.with(best.frames, fewer);
            if fails(&trial) {
                best = trial;
                progress = true;
            } else {
                i += 1;
            }
        }
        if !progress {
            return best;
        }
    }
}

/// The disturbances that start before frame `frames`.
fn keep_before(disturbances: &[Disturbance], frames: u32) -> Vec<Disturbance> {
    disturbances
        .iter()
        .filter(|d| d.frame < frames)
        .copied()
        .collect()
}

/// A failure's report: the scenario, the invariant, and the frames around it, minimized.
#[must_use]
pub fn report(scenario: &Scenario, violation: &Violation) -> String {
    let class = known(scenario, &run(scenario), violation);
    let small = shrink(scenario, violation);
    let small_run = run(&small);
    let mut out = format!(
        "{}\n  violated: {} at frame {} ({}){}\n",
        scenario.summary(),
        violation.invariant,
        violation.frame,
        violation.detail,
        class.map_or(String::new(), |c| format!(" [known: {c}]")),
    );
    if let Some(v) = check(&small, &small_run)
        .into_iter()
        .find(|v| v.invariant == violation.invariant)
    {
        let _ = write!(
            out,
            "minimized: {}\n  violated: {} at frame {} ({})\n{}",
            small.summary(),
            v.invariant,
            v.frame,
            v.detail,
            frames_around(&small_run, &small, v.frame)
        );
    }
    out
}
