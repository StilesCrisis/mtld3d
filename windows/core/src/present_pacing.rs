//! Frame pacing under a present clock: which clocked frames the display shows, and when.
//!
//! `Present` returns on a clock of its own ([`crate::present_clock`]), so
//! nothing here paces the game: each frame names the earliest time it is
//! shown ([`ClockSchedule`]), and the display shows one frame a refresh.
//! This module makes every choice the presenter makes for those frames and
//! nothing else: it reads no clock, touches no Metal object and keeps no
//! atomics. The presenter hands it the frames waiting ([`WaitingFrames`]),
//! the time and the display's refresh, and reports when each committed
//! frame reached the screen; [`PresentPacer::next`] says what to do.
//!
//! The pacer keeps a model of the display (`Display`), learned from when
//! frames reach the screen: where its refreshes fall, how long a frame
//! takes from its time to the screen (the compositor's latency), and which
//! refresh each frame committed but not yet shown takes. With it every
//! refresh is given to the newest frame that can be shown on it:
//!
//! * A frame is shown on the first refresh its time and the latency reach,
//!   and after the frames committed before it, one a refresh.
//! * Of frames that would share a refresh, or where an older one would hold
//!   a newer one past the refresh it could have, the older is dropped. That
//!   one rule thins a clock faster than the display to its refreshes, takes
//!   out the frames a game catching up after a hitch sends faster than the
//!   display shows them, and drops the one frame that lets a queue behind a
//!   late frame empty.
//! * A frame a newer one could still take the refresh from is committed only
//!   at the last moment that refresh allows, so the newer one has until then
//!   to come; any other is committed at once.
//!
//! Until the display has shown a frame the pacer knows none of this: it
//! presents the oldest frame at its time, and an older frame gives way once
//! a newer one is due.
//!
//! A frame is shown a fixed headroom after its tick, room for its GPU work,
//! or the same headroom after its `Present` when that came later. The
//! headroom is fixed at [`HEADROOM_NS`], no more than the clock's queue,
//! `queue frames` periods, where a frame would be shown after the next ones.
//! Too little and frames finish after their time, so the display drops or
//! holds them; too much only adds latency. A fixed time keeps the latency on
//! screen the same from the first frame to the last, where a game's own
//! timing offset can absorb it.

use mtld3d_shared::frame_metadata::PresentSchedule;

/// The headroom: 6.25 ms after the tick.
///
/// Three quarters of a 120 Hz period and three eighths of a 60 Hz one. All
/// but the rarest frames of a game that keeps to either rate finish inside
/// it, those rendered at 1920x1080 included, and a frame shown a fraction
/// of a refresh after its tick adds little latency.
pub const HEADROOM_NS: u64 = 6_250_000;

/// How long before a refresh's last moment the presenter commits a frame it held for it.
///
/// Room for the presenter's wake, its drawable and its present's GPU work;
/// never more than a third of a refresh.
const COMMIT_MARGIN_NS: u64 = 1_500_000;

/// How far before a frame's time and latency a refresh of the grid may fall and still show it.
const GRID_SLACK_NS: u64 = 100_000;

/// Frames committed and not yet reported shown that the pacer follows.
const FOLLOWED: usize = 8;

/// Off-grid sightings, two for each and one off for each on, past which the display has no grid.
const OFF_GRID_LIMIT: u32 = 8;

/// Frames shown after the refresh the model gave them, after which its latency grows.
///
/// Each within [`MISS_REPORTS`] of the one before, with no frame shown on
/// the refresh the model made sure of between.
const MISSES_TO_GROW: u32 = 2;

/// Reports within which a miss follows the one before to count toward a growth.
///
/// At the display's rate a frame has a free refresh before it only after a
/// drop: a compositor that holds the window misses every few frames, while
/// a refresh the display lost leaves one miss a queue then stands behind.
const MISS_REPORTS: u32 = 4;

/// Lower bounds on the latency in a window: the most of this window and the last is the bound.
const FLOOR_WINDOW: u32 = 64;

/// How far past a refresh's edge a frame is sure of the next, when the latency varies.
///
/// Frames at the edge both make the refresh and miss it: this is the
/// variance the compositor's latency is seen to have at the least.
const EDGE_MARGIN_NS: u64 = 250_000;

/// The most past what frames needed a missed refresh may need and still show the latency varies.
///
/// A Mac panel's compositor is seen to vary by up to 2.6 ms; more is a
/// refresh the display lost, or the latency grown.
const fn edge_limit(refresh_ns: u64) -> u64 {
    refresh_ns / 3
}

/// Turns between frames that made a refresh and ones that missed one that show the latency varies.
///
/// Counted in two edge windows: more than a drift past the refresh, a
/// lost refresh and the frame after it, and a growth give.
const EDGE_FLIPS: u32 = 4;

/// How close a frame that made its refresh and one that missed one count as a turn.
///
/// Frames of a clock drifting against the display come a microsecond or
/// so apart.
const EDGE_TOLERANCE_NS: u64 = 10_000;

/// Frames in a window that misses showing the latency varies are counted in: a second at 120 Hz.
const EDGE_WINDOW: u32 = 120;

/// How far ahead of its commit a frame's time is for its request to be when the display got it.
const EXACT_AHEAD_NS: u64 = 2_000_000;

/// The longest from a refresh to the report of the frame it showed.
///
/// Metal runs presented handlers on its own thread, a fraction of a
/// millisecond after the refresh, later under load: a frame with no report
/// this long after its expected refresh was not shown on it.
const REPORT_GRACE_NS: u64 = 4_000_000;

/// Frames reported late in a row before a queue is tested for ([`PresentPacer::queue_test`]).
const QUEUE_RUN: u32 = 8;

/// Late frames in a row before a queue is tested for, on a display known to be quick.
///
/// One that has shown a frame within an eighth of a refresh of its request:
/// its lateness is then no compositor's.
const QUEUE_RUN_SURE: u32 = 3;

/// Late frames in a row after a drop that left frames as late before a queue is tested for again.
///
/// Doubled for each such drop in a row, to [`MAX_RETEST_DOUBLINGS`]: a
/// compositor that is slow drops a frame that seldom, and a queue left once
/// it no longer is (a system dialog gone) is emptied.
const RETEST_RUN: u32 = 60;

/// Frames reported after a queue test's drop that show whether it emptied a refresh of a queue.
const PROBE_FRAMES: u32 = 3;

/// The doublings of the retest run while the latency is seen to vary.
///
/// A test every 64 runs, half a minute at 120 Hz.
const MAX_EDGE_RETEST_DOUBLINGS: u32 = 6;

/// The most times [`RETEST_RUN`] is doubled: a test every 32 of its runs, 16 s at 120 Hz.
///
/// A latency a refresh longer than a frame was once seen to take reads as
/// a queue, and each test of it costs a frame: tested that seldom once it
/// is seen to hold. A queue a system dialog left is emptied sooner, after
/// the few tests the dialog saw.
const MAX_RETEST_DOUBLINGS: u32 = 5;

/// No latency seen yet.
const NO_LATENCY: u64 = u64::MAX;

/// A `ProMotion` panel's tick: its refreshes fall on a 240 Hz clock, two ticks apart at least.
///
/// Apple lists `ProMotion`'s frame intervals as 8, 12, 16, 20, 25 and 33 ms
/// (120, 80, 60, 48, 40 and 30 Hz): whole ticks of 4.17 ms. A frame a hair
/// late for a refresh is shown a tick later, not a refresh later, and the
/// panel's refreshes after it follow from there: every gap between frames a
/// `MacBook Pro`'s panel was seen to show is a whole number of ticks.
const PROMOTION_TICK_NS: u64 = 4_166_667;

/// The grid an adaptive display of fastest refresh `refresh_ns` may show frames on.
///
/// A `ProMotion` panel's tick, where the refresh is a whole number of them,
/// two or more (to a percent): its fastest refresh is two, and a host may name
/// a display mode's rate instead (60 Hz, four). Any other adaptive display's
/// refresh: it has no finer grid, and one that starts a refresh for each frame
/// is found to have none at all.
const fn adaptive_grid(refresh_ns: u64) -> u64 {
    let ticks = (refresh_ns + PROMOTION_TICK_NS / 2) / PROMOTION_TICK_NS;
    if ticks >= 2 && refresh_ns.abs_diff(ticks * PROMOTION_TICK_NS) <= refresh_ns / 100 {
        refresh_ns / ticks
    } else {
        refresh_ns
    }
}

/// The fastest refresh of an adaptive display told a refresh of `refresh_ns`.
///
/// A `ProMotion` panel's is two ticks whatever rate a host names (a 60 Hz
/// display mode is four): a frame a tick late is shown a tick later, not a
/// named refresh later, and a frame half that refresh after the last can be
/// shown. Any other display's is the refresh it is told.
const fn fastest_refresh(refresh_ns: u64, adaptive: bool) -> u64 {
    let tick = adaptive_grid(refresh_ns);
    if adaptive && tick < refresh_ns {
        2 * tick
    } else {
        refresh_ns
    }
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

/// The headroom for the frame `wire` describes: [`HEADROOM_NS`], within its clock's cap.
#[must_use]
pub const fn headroom_for(wire: &PresentSchedule) -> u64 {
    let cap = cap_ns(wire.period_ns, wire.queue_frames);
    let headroom = if HEADROOM_NS < cap { HEADROOM_NS } else { cap };
    if headroom == 0 { 1 } else { headroom }
}

/// [`COMMIT_MARGIN_NS`], at most a third of a refresh.
const fn commit_margin(refresh_ns: u64) -> u64 {
    if COMMIT_MARGIN_NS < refresh_ns / 3 {
        COMMIT_MARGIN_NS
    } else {
        refresh_ns / 3
    }
}

/// Whether the frame after `schedule`'s may contend with it for a refresh.
///
/// Frames of a clock at least nearly as slow as the display, on their
/// ticks, are a refresh or more apart, and which refresh each takes follows
/// from the one before: two on one refresh is a drift's wrap, which the
/// bound the model is sure of shows. A late frame, or one of a clock well
/// faster than the display, can share a refresh with the next frame by
/// where it falls in the latency's bounds; the newer is then shown.
const fn contends(schedule: ClockSchedule, refresh_ns: u64) -> bool {
    schedule.late() || schedule.period_ns < refresh_ns / 4 * 3
}

/// When a clocked frame can be shown, its tick, and the period of the clock that named it.
///
/// All on the host clock; all 0 for a frame no present clock paces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockSchedule {
    /// The earliest the frame is shown: the headroom after its tick, or after a later `Present`.
    ///
    /// Once the pacer presents the frame, the time handed to
    /// `presentDrawable atTime:`, never earlier.
    pub at_ns: u64,
    /// The tick its `Present` returned on.
    pub tick: u64,
    pub period_ns: u64,
    /// The headroom its time was given ([`headroom_for`]).
    pub headroom_ns: u64,
}

impl ClockSchedule {
    /// No present clock: the frame is presented as soon as it is finished.
    pub const NONE: Self = Self {
        at_ns: 0,
        tick: 0,
        period_ns: 0,
        headroom_ns: 0,
    };

    /// When the frame `wire` describes can be shown: [`headroom_for`] after its tick.
    ///
    /// A `Present` later than its tick plus the headroom leaves its frame
    /// the headroom from when it came, room for its GPU work; which refresh
    /// then shows it is the pacer's choice.
    #[must_use]
    pub const fn for_frame(wire: &PresentSchedule) -> Self {
        let headroom = headroom_for(wire);
        let on_tick = wire.tick_ns + headroom;
        let came = wire.presented_ns + headroom;
        Self {
            at_ns: if on_tick > came { on_tick } else { came },
            tick: wire.tick_ns,
            period_ns: wire.period_ns,
            headroom_ns: headroom,
        }
    }

    /// Whether a present clock paces the frame.
    #[must_use]
    pub const fn clocked(self) -> bool {
        self.at_ns != 0
    }

    /// Whether its `Present` came too late for its tick's time.
    #[must_use]
    pub const fn late(self) -> bool {
        self.at_ns > self.tick.saturating_add(self.headroom_ns)
    }

    /// The earliest time the next frame of the same clock can be shown at, at `now_ns`.
    ///
    /// Its tick is at least a period after this one's, and its `Present`
    /// comes no sooner than now; either way it takes a headroom more.
    const fn next_at(self, now_ns: u64) -> u64 {
        let tick = self.tick.saturating_add(self.period_ns);
        let from = if tick > now_ns { tick } else { now_ns };
        from.saturating_add(self.headroom_ns)
    }
}

/// The frames waiting for the presenter, oldest first, as the pacer reads and drops them.
///
/// The presenter's queue of packets implements it; the pacer never holds a
/// frame, so the queue stays the presenter's and nothing is allocated.
pub trait WaitingFrames {
    /// How many frames are waiting.
    fn count(&self) -> usize;

    /// The `index`th oldest frame's sequence and schedule.
    fn frame(&self, index: usize) -> (u64, ClockSchedule);

    /// Give the `index`th oldest frame a new time.
    fn retime(&mut self, index: usize, schedule: ClockSchedule);

    /// Drop the `index`th oldest frame unpresented, for `why`.
    fn drop_frame(&mut self, index: usize, why: Dropped);
}

/// Why the pacer dropped a frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Dropped {
    /// A newer frame takes its refresh, or would be held past its own refresh behind it.
    Superseded,
    /// No clock timed it, and a newer frame waits.
    Unclocked,
}

/// What the presenter does next.
pub enum Next {
    /// Commit the oldest waiting frame, at the time its schedule now names.
    Present(Present),
    /// Commit nothing before `until_ns`, unless a new frame comes to take the oldest's refresh.
    Wait { until_ns: u64 },
    /// No frame waits.
    Idle,
}

/// The frame the presenter commits: the oldest waiting, at its time.
pub struct Present {
    pub seq: u64,
    pub schedule: ClockSchedule,
    /// When the model expects the display to show it (0: no model yet).
    expect_ns: u64,
    /// Its own time, before any frame ahead of it moved it to a later refresh.
    own_ns: u64,
}

/// What a committed frame's presented handler reports back ([`PresentPacer::shown`]).
pub struct Watch {
    seq: u64,
}

/// The pacing of one device's clocked frames: its model of the display and the frames it follows.
///
/// The presenter owns one per device and holds it in a lock that the
/// presented handlers of committed frames take briefly to report when the
/// display showed them.
pub struct PresentPacer {
    /// The refresh the model was learned at; another starts it again (0: unknown).
    refresh_ns: u64,
    display: Display,
    /// Frames committed and not yet reported shown, oldest first.
    followed: [Followed; FOLLOWED],
    /// The first of `followed` in use.
    head: usize,
    /// How many of `followed` are in use.
    len: usize,
    /// When the display last showed a frame (0: none yet).
    last_shown_ns: u64,
    /// The refresh a frame is held for, a newer one to come (0: none).
    holding: u64,
    /// The display can vary its rate ([`Self::next`]).
    adaptive: bool,
    /// Frames reported in a row half a refresh or more after their request ([`Self::queue_test`]).
    late_run: u32,
    /// A queue was tested for since a frame was last shown close to its request.
    ///
    /// None is tested for again until one is, or until frames still queued
    /// come half a refresh sooner after their own time than before the drop:
    /// the drop emptied one refresh of a deeper queue, and the next is tested
    /// for ([`Self::queue_test`] also tests again after a run of queued frames).
    tested: bool,
    /// Tests in a row that dropped a frame and left frames as late.
    futile: u32,
    /// How long after its own time the last frame reported was shown.
    took_ns: u64,
    /// The oldest frame waiting when the pacer last looked, and when it first saw it.
    seen: (u64, u64),
    /// Frames reported in a row that a queue held.
    ///
    /// Each was shown half a refresh or more past the first refresh
    /// [`Self::soonest_took_ns`] after its own time.
    queued_run: u32,
    /// The soonest after its own time any frame has been shown at this refresh.
    soonest_took_ns: u64,
    /// [`Self::took_ns`] at the last queue test's drop.
    tested_took_ns: u64,
    /// Frames reported since the last queue test's drop.
    since_test: u32,
    /// The next frame committed follows a queue test's drop.
    ///
    /// It goes to the display at once, as where it lands tells a queue from
    /// a slow display.
    probe: bool,
    /// Events for the presenter's log ([`Self::take_events`]): queue tests and the latency's moves.
    events: Vec<String>,
    /// The schedule on a panel of ticks, once its frames are seen on them.
    ticks: ticks::Ticks,
}

/// A committed frame the pacer follows until the display shows it.
struct Followed {
    seq: u64,
    /// When it could first go to the display: its time, or its commit if later.
    request_ns: u64,
    /// When the model expects it shown (0: committed before the model knew).
    expect_ns: u64,
    /// When it is most likely shown ([`Display::likely`]; 0: committed before the model knew).
    likely_ns: u64,
    /// Its time was well after its commit ([`EXACT_AHEAD_NS`]), so the display got it then.
    exact: bool,
    /// Its own time, or its commit if later.
    ///
    /// A frame moved to a later refresh by those ahead of it keeps the one
    /// it would have had alone.
    own_ns: u64,
    /// Its time was chosen for a tick ([`ticks`]): its expected time is that tick.
    on_tick: bool,
}

impl Followed {
    const EMPTY: Self = Self {
        seq: 0,
        request_ns: 0,
        expect_ns: 0,
        likely_ns: 0,
        exact: false,
        own_ns: 0,
        on_tick: false,
    };
}

/// What the pacer has learned of the display from the frames it showed.
///
/// A frame goes to the display at its request (its time, or its commit if
/// later) and is shown on the first refresh at least the compositor's latency
/// after it, one frame a refresh. The latency is known only between bounds:
/// no frame takes less, so the least time any took is the upper bound, and a
/// frame that missed a refresh no other frame took had a latency longer than
/// the time from its request to that refresh, the lower bound. Between them
/// a frame's refresh is sure or one of two.
struct Display {
    /// A refresh the display showed a frame on (0: none yet).
    anchor_ns: u64,
    /// The least time from a frame's request to the screen seen ([`NO_LATENCY`]: none).
    ///
    /// Grows only when frames keep missing the refresh it makes sure of
    /// ([`MISSES_TO_GROW`]), as when the compositor takes over from a direct
    /// display.
    latency_ns: u64,
    /// The lower bound on the latency, this window and the last ([`FLOOR_WINDOW`]; 0: none).
    floor_ns: [u64; 2],
    /// On a panel of ticks, the most a frame that missed a tick by under one needed (0: none).
    ///
    /// A tick is a fraction of the latency's spread: frames land on either
    /// side of one as their clock drifts across it, and the upper bound is
    /// kept past the most any needed. Kept until the display changes: a
    /// latency that falls costs at most a tick, where one forgotten costs a
    /// frame shown a tick early and the next a tick late.
    most_ns: u64,
    /// Lower bounds seen this window.
    floor_seen: u32,
    /// The most a frame that missed a refresh close to the upper bound needed, in two windows.
    edge_ns: [u64; 2],
    /// Turns between frames that made a refresh and frames that missed one, in two windows.
    edge_flips: [u32; 2],
    /// Whether the last frame seen close to the upper bound missed its refresh (`None`: none seen).
    edge_missed: Option<bool>,
    /// Frames learned from this edge window ([`EDGE_WINDOW`]).
    edge_frames: u32,
    /// Frames shown after the refresh the model made sure of, toward a growth ([`MISSES_TO_GROW`]).
    misses: u32,
    /// Reports since the last of them.
    since_miss: u32,
    /// Frames seen off the grid of refreshes, counted up by two and down by one.
    off_grid: u32,
    /// The grid frames are shown on (0: the refresh).
    ///
    /// A `ProMotion` panel's is its tick once seen ([`Self::tick_ns`]), half
    /// its fastest refresh: a frame is shown on any tick at least a refresh
    /// after the frame before.
    grid_ns: u64,
    /// The tick an adaptive display may turn out to show frames on ([`adaptive_grid`]; 0: none).
    ///
    /// Its grid once a frame is seen shown half a refresh off the grid of
    /// refreshes, or an odd number of ticks after the frame before: a panel
    /// held at its rate shows a late frame a refresh later, a `ProMotion`
    /// panel a tick later.
    tick_ns: u64,
}

impl Display {
    const UNKNOWN: Self = Self {
        anchor_ns: 0,
        latency_ns: NO_LATENCY,
        floor_ns: [0; 2],
        most_ns: 0,
        floor_seen: 0,
        edge_ns: [0; 2],
        edge_flips: [0; 2],
        edge_missed: None,
        edge_frames: 0,
        misses: 0,
        since_miss: 0,
        off_grid: 0,
        grid_ns: 0,
        tick_ns: 0,
    };

    /// The grid frames are shown on, for a display of fastest refresh `refresh_ns`.
    const fn grid(&self, refresh_ns: u64) -> u64 {
        if self.grid_ns == 0 {
            refresh_ns
        } else {
            self.grid_ns
        }
    }

    /// Whether the display starts a refresh for each frame, not on a grid (free adaptive).
    const fn free(&self) -> bool {
        self.off_grid >= OFF_GRID_LIMIT
    }

    /// The first point of the grid at or after `t`; `t` itself on a display with no grid.
    const fn grid_up(&self, t: u64, refresh_ns: u64) -> u64 {
        let anchor = self.anchor_ns;
        let grid = self.grid(refresh_ns);
        if self.free() || anchor == 0 || grid == 0 {
            return t;
        }
        if t >= anchor {
            anchor + (t - anchor).div_ceil(grid) * grid
        } else {
            anchor - (anchor - t) / grid * grid
        }
    }

    /// The most a frame close to the upper bound needed, when the latency varies (0: it does not).
    ///
    /// Frames whose time puts them as far from a refresh as the latency
    /// make it now and then and miss it now and then when the compositor's
    /// time varies from frame to frame: they turn from one to the other
    /// again and again ([`EDGE_FLIPS`]). A latency that holds turns once as
    /// the clock's drift carries frames past the refresh, and one that grows
    /// once, as does a refresh the display lost and the frame after it.
    const fn edge(&self) -> u64 {
        if self.free() || self.edge_flips[0].saturating_add(self.edge_flips[1]) < EDGE_FLIPS {
            return 0;
        }
        let edge = if self.edge_ns[0] > self.edge_ns[1] {
            self.edge_ns[0]
        } else {
            self.edge_ns[1]
        };
        if edge > self.latency_ns {
            edge
        } else {
            self.latency_ns
        }
    }

    /// Whether the latency is seen to vary: by its edge, or on a panel of ticks by a tick missed.
    const fn varies(&self) -> bool {
        self.edge() != 0 || self.most_ns != 0
    }

    /// Forget how far the latency was seen to vary.
    const fn forget_edge(&mut self) {
        self.edge_ns = [0; 2];
        self.edge_flips = [0; 2];
        self.edge_missed = None;
    }

    /// Count a frame that made its refresh in less than one that missed needed, or the reverse.
    const fn edge_seen(&mut self, missed: bool) {
        if let Some(was) = self.edge_missed
            && was != missed
        {
            self.edge_flips[0] = self.edge_flips[0].saturating_add(1);
        }
        self.edge_missed = Some(missed);
    }

    /// The lower bound on the latency.
    ///
    /// What frames were seen to need while it varies ([`Self::edge`]), else
    /// the most seen in two windows, or a refresh under the upper.
    const fn floor(&self, refresh_ns: u64) -> u64 {
        if self.free() {
            return self.latency_ns;
        }
        let seen = if self.floor_ns[0] > self.floor_ns[1] {
            self.floor_ns[0]
        } else {
            self.floor_ns[1]
        };
        let edge = self.edge();
        if edge != 0 {
            edge
        } else if seen != 0 && seen < self.latency_ns {
            seen
        } else {
            self.latency_ns.saturating_sub(self.grid(refresh_ns))
        }
    }

    /// The upper bound on the latency: the least seen, or more when the latency varies.
    ///
    /// When it varies ([`Self::edge`]), a frame is sure of a refresh only
    /// a margin past the most a frame was seen to need: frames whose time
    /// falls closer make it now and then and miss it now and then. On a
    /// panel of ticks it is never under a margin past the most a frame that
    /// missed a tick needed ([`Self::most_ns`]).
    const fn upper(&self) -> u64 {
        let edge = self.edge();
        let upper = if edge != 0 && self.latency_ns != NO_LATENCY {
            edge + EDGE_MARGIN_NS
        } else {
            self.latency_ns
        };
        let most = self.most_ns + EDGE_MARGIN_NS;
        if self.most_ns != 0 && upper != NO_LATENCY && most > upper {
            most
        } else {
            upper
        }
    }

    /// The first refresh a frame that goes to the display at `t` can be shown on.
    ///
    /// The refresh after its request plus the lower bound, the bound being
    /// strict; a refresh a hair past that ([`GRID_SLACK_NS`]) is not counted,
    /// as the grid is learned from reports to the nanosecond.
    const fn soonest(&self, t: u64, refresh_ns: u64) -> u64 {
        if self.free() {
            return t.saturating_add(self.latency_ns);
        }
        self.grid_up(
            t.saturating_add(self.floor(refresh_ns)) + slack(self.grid(refresh_ns)) + 1,
            refresh_ns,
        )
    }

    /// The refresh a frame that goes to the display at `t` most likely makes: the soonest.
    ///
    /// A compositor hands a frame to the display within a fraction of a
    /// millisecond of its request far more often than not, so a frame most
    /// likely makes the first refresh the lower bound allows; the upper bound
    /// is kept by the frames that came later, and plans only what must not be
    /// missed ([`Self::show`]).
    const fn likely(&self, t: u64, refresh_ns: u64) -> u64 {
        self.soonest(t, refresh_ns)
    }

    /// The refresh a frame that goes to the display at `t` is sure to make (the upper bound).
    const fn sure(&self, t: u64, refresh_ns: u64) -> u64 {
        let reached = t.saturating_add(self.upper());
        if self.free() {
            return reached;
        }
        self.grid_up(
            reached.saturating_sub(slack(self.grid(refresh_ns))),
            refresh_ns,
        )
    }

    /// The refresh a frame at `t` is sure to make, after one shown at `busy_ns` (0: none waits).
    ///
    /// Frames are planned on the refreshes they are sure of: one planned on
    /// a sooner refresh it then missed would take a newer frame's.
    const fn show(&self, t: u64, busy_ns: u64, refresh_ns: u64) -> u64 {
        let own = self.sure(t, refresh_ns);
        if busy_ns == 0 {
            return own;
        }
        // The first point of the grid a refresh after the frame ahead.
        let after = if self.free() {
            busy_ns + refresh_ns
        } else {
            self.grid_up(busy_ns + refresh_ns - self.grid(refresh_ns) / 2, refresh_ns)
        };
        if own > after { own } else { after }
    }

    /// The time to hand `presentDrawable atTime:` for a frame held to the refresh at `shows_ns`.
    ///
    /// Midway between the latest time sure to make that refresh and the
    /// earliest that could make the one before, so the refresh it lands on
    /// does not turn on the latency within its bounds; never before its own
    /// time.
    const fn request(&self, at_ns: u64, shows_ns: u64, refresh_ns: u64) -> u64 {
        let sure = shows_ns.saturating_sub(self.upper());
        let mid = if self.free() {
            sure
        } else {
            // On a panel of ticks the reports show only how near a tick a
            // frame landed, never how little the latency can be: the frame is
            // taken to reach the panel at once, no sooner than the tick before.
            let floor = if self.grid_ns == 0 {
                self.floor(refresh_ns)
            } else {
                0
            };
            let sooner = shows_ns
                .saturating_sub(self.grid(refresh_ns))
                .saturating_sub(floor);
            sooner + sure.saturating_sub(sooner) / 2
        };
        if mid > at_ns { mid } else { at_ns }
    }

    /// The last moment to commit a frame sure to make the refresh at `shows_ns`.
    ///
    /// On a panel of ticks an eighth of a tick sooner: the presenter's wake
    /// from its wait is late by up to a few hundred microseconds, and a
    /// frame committed that late is not sure of the tick.
    const fn deadline(&self, shows_ns: u64, refresh_ns: u64) -> u64 {
        shows_ns
            .saturating_sub(self.upper())
            .saturating_sub(commit_margin(refresh_ns))
            .saturating_sub(self.grid_ns / 8)
    }

    /// Learn from a frame requested at `request_ns` and shown at `shown_ns`.
    ///
    /// The frame before it was shown at `previous_ns` (0: none seen).
    ///
    /// `exact`: its request is when it reached the display, its commit and
    /// GPU work done well before, so a refresh it missed bounds the latency
    /// from below.
    ///
    /// `tested`: a queue test's drop came within [`PROBE_FRAMES`] reports
    /// before it (counting the frame committed ahead of the drop), and the
    /// test, not a refresh it missed, says whether the latency grew.
    const fn learn(
        &mut self,
        request_ns: u64,
        exact: bool,
        tested: bool,
        previous_ns: u64,
        shown_ns: u64,
        refresh_ns: u64,
    ) {
        let sure = if self.latency_ns == NO_LATENCY {
            0
        } else {
            self.sure(request_ns, refresh_ns)
        };
        self.place(previous_ns, shown_ns, refresh_ns);
        self.since_miss = self.since_miss.saturating_add(1);
        // Misses that show the latency varies count within two windows of
        // frames; once enough have, what they showed is kept until the
        // latency is seen to grow or fall.
        self.edge_frames += 1;
        if self.edge_frames >= EDGE_WINDOW {
            self.edge_frames = 0;
            if self.edge() == 0 {
                self.edge_ns = [0, self.edge_ns[0]];
                self.edge_flips = [0, self.edge_flips[0]];
            }
        }
        // The report carries the display's jitter: the bounds are taken from
        // the refresh it marks, as a jittered report would push either bound
        // past the latency by the jitter.
        let grid = self.grid(refresh_ns);
        let shown_ns = if self.free() {
            shown_ns
        } else {
            self.grid_up(shown_ns.saturating_sub(grid / 2), refresh_ns)
        };
        // The point of the grid before this frame's could have shown it: it
        // was a refresh after the frame before.
        let free_before = previous_ns != 0 && previous_ns + refresh_ns + grid / 2 <= shown_ns;
        let took = shown_ns.saturating_sub(request_ns);
        // A frame that made its refresh in no more than one that missed one
        // needed: the latency it took is not the latency that one did.
        let floor = if self.floor_ns[0] > self.floor_ns[1] {
            self.floor_ns[0]
        } else {
            self.floor_ns[1]
        };
        let floor = if self.edge_ns[0] > floor {
            self.edge_ns[0]
        } else {
            floor
        };
        let floor = if self.edge_ns[1] > floor {
            self.edge_ns[1]
        } else {
            floor
        };
        if floor != 0 && took <= floor + EDGE_TOLERANCE_NS && floor < took + edge_limit(refresh_ns)
        {
            self.edge_seen(false);
        }
        if took < self.latency_ns {
            self.latency_ns = took;
            self.misses = 0;
            if self.floor_ns[0] >= took || self.floor_ns[1] >= took {
                self.floor_ns = [0; 2];
            }
            // An edge a good part of a refresh above it was a latency that
            // has since fallen, as when the compositor hands the layer back
            // to the display; one within that is the latency varying.
            if self.edge_ns[0] >= took + refresh_ns / 2 || self.edge_ns[1] >= took + refresh_ns / 2
            {
                self.forget_edge();
            }
        } else if sure != 0 && free_before && !tested && shown_ns > sure + grid / 2 {
            if self.since_miss > MISS_REPORTS {
                self.misses = 0;
            }
            self.since_miss = 0;
            self.misses += 1;
            if self.misses >= MISSES_TO_GROW {
                self.misses = 0;
                self.latency_ns = self.latency_ns.saturating_add(grid / 4);
                self.forget_edge();
            }
        } else if sure == 0 || shown_ns <= sure + grid / 2 {
            // A frame on the refresh the model made sure of ends a run of
            // misses. One shown later behind the frame before it, with no
            // free refresh between, says nothing of the latency: a run of
            // misses at the display's rate has only those between its drops.
            // Nor does one a queue test is still judged on (`tested`): the
            // test tells a queue from a slower display.
            self.misses = 0;
        }
        if exact && free_before && !self.free() {
            let missed = shown_ns.saturating_sub(grid).saturating_sub(request_ns);
            // A miss within reach of the most a frame was seen to need (not
            // of the upper bound: a latency that varies is learned from misses
            // past that bound) shows how much it varies.
            let needed = if self.edge_ns[0] > self.edge_ns[1] {
                self.edge_ns[0]
            } else {
                self.edge_ns[1]
            };
            let needed = if needed > self.latency_ns {
                needed
            } else {
                self.latency_ns
            };
            // One far past it is a refresh the display lost, or the latency
            // grown: neither says how much it varies. A growth forgets that
            // when the bound moves.
            if missed < needed + edge_limit(refresh_ns)
                && took > grid
                && missed + EDGE_TOLERANCE_NS >= self.latency_ns
            {
                // A frame that missed its refresh needing as much as one that
                // made one took, or all but.
                self.edge_seen(true);
                if missed > self.edge_ns[0] {
                    self.edge_ns[0] = missed;
                }
            }
            if self.grid_ns != 0 && missed < grid && missed > self.most_ns {
                self.most_ns = missed;
            }
            if missed < self.latency_ns && missed > self.floor_ns[0] {
                self.floor_ns[0] = missed;
            }
            self.floor_seen += 1;
            if self.floor_seen >= FLOOR_WINDOW {
                self.floor_seen = 0;
                self.floor_ns = [0, self.floor_ns[0]];
            }
        }
    }

    /// Move the grid to a refresh seen at `shown_ns`; count it off the grid if it is.
    const fn place(&mut self, previous_ns: u64, shown_ns: u64, refresh_ns: u64) {
        let anchor = self.anchor_ns;
        let grid = self.grid(refresh_ns);
        // Two frames shown an odd number of ticks apart: the panel shows frames
        // on its ticks. Every gap of a panel held at its rate is whole refreshes,
        // and frames alternating a tick either side of the grid of refreshes (3
        // and 5 ticks apart) leave no single frame a tick off the anchor, which
        // moves half way to each.
        if self.grid_ns == 0
            && self.tick_ns != 0
            && self.tick_ns < grid
            && previous_ns != 0
            && shown_ns > previous_ns
            && ((shown_ns - previous_ns) % grid).abs_diff(self.tick_ns) <= grid / 16
        {
            self.grid_ns = self.tick_ns;
            self.anchor_ns = shown_ns;
            return;
        }
        if anchor == 0 || grid == 0 {
            self.anchor_ns = shown_ns;
            return;
        }
        let on_grid = if shown_ns >= anchor {
            anchor + (shown_ns - anchor + grid / 2) / grid * grid
        } else {
            anchor - (anchor - shown_ns + grid / 2) / grid * grid
        };
        let off = shown_ns.abs_diff(on_grid);
        if self.grid_ns == 0
            && self.tick_ns != 0
            && self.tick_ns < grid
            && off.abs_diff(self.tick_ns) <= grid / 8
        {
            // A tick off the grid of refreshes: the panel shows frames on its ticks.
            self.grid_ns = self.tick_ns;
            self.anchor_ns = shown_ns;
            return;
        }
        if off > grid / 4 {
            self.off_grid = if self.off_grid + 2 < 2 * OFF_GRID_LIMIT {
                self.off_grid + 2
            } else {
                2 * OFF_GRID_LIMIT
            };
        } else {
            self.off_grid = self.off_grid.saturating_sub(1);
        }
        // Half way to what was seen: a report's jitter moves the grid little,
        // a display's drift from its nominal rate is followed.
        self.anchor_ns = if self.free() {
            shown_ns
        } else if shown_ns >= on_grid {
            on_grid + (shown_ns - on_grid) / 2
        } else {
            on_grid - (on_grid - shown_ns) / 2
        };
    }
}

/// [`GRID_SLACK_NS`], at most a sixteenth of a refresh.
const fn slack(refresh_ns: u64) -> u64 {
    if GRID_SLACK_NS < refresh_ns / 16 {
        GRID_SLACK_NS
    } else {
        refresh_ns / 16
    }
}

impl Default for PresentPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl PresentPacer {
    /// A pacer that has seen no frame.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            refresh_ns: 0,
            display: Display::UNKNOWN,
            followed: [const { Followed::EMPTY }; FOLLOWED],
            head: 0,
            len: 0,
            last_shown_ns: 0,
            holding: 0,
            adaptive: false,
            late_run: 0,
            tested: false,
            futile: 0,
            took_ns: 0,
            queued_run: 0,
            soonest_took_ns: u64::MAX,
            seen: (0, 0),
            tested_took_ns: 0,
            since_test: PROBE_FRAMES + 1,
            probe: false,
            events: Vec::new(),
            ticks: ticks::Ticks::NONE,
        }
    }

    /// The events since the last call, oldest first, for the presenter's log.
    pub fn take_events(&mut self) -> Vec<String> {
        core::mem::take(&mut self.events)
    }

    /// Note an event for the log; past 256 waiting, the newest are lost.
    fn note(&mut self, event: String) {
        if self.events.len() < 256 {
            self.events.push(event);
        }
    }

    /// What the presenter does next with the frames waiting, at `now_ns`.
    ///
    /// The display refreshes every `refresh_ns` at its fastest (0: unknown),
    /// and slower too if `adaptive`.
    ///
    /// Drops the frames the display has no refresh for ([`Dropped`]), and
    /// names the oldest left to commit, or a time to wait for.
    pub fn next(
        &mut self,
        frames: &mut impl WaitingFrames,
        now_ns: u64,
        refresh_ns: u64,
        adaptive: bool,
    ) -> Next {
        let refresh_ns = fastest_refresh(refresh_ns, adaptive);
        self.set_refresh(refresh_ns, adaptive);
        // A frame no clock timed (one queued before a `Reset` took the device
        // to the clock) gives way to any newer one.
        while frames.count() > 1 && !frames.frame(0).1.clocked() {
            frames.drop_frame(0, Dropped::Unclocked);
        }
        if frames.count() == 0 {
            return Next::Idle;
        }
        let (oldest, _) = frames.frame(0);
        if self.seen.0 != oldest || self.seen.1 == 0 {
            self.seen = (oldest, now_ns);
        }
        if !frames.frame(0).1.clocked() || !self.modeled() {
            return Self::next_unmodeled(frames, now_ns);
        }
        if self.ticks.known() {
            return self.next_ticked(frames, now_ns);
        }
        let refresh = refresh_ns;
        // A frame under a queue test waits for the next and gives it its
        // refresh; the next is then no longer under test.
        let mut test = self.queue_test(frames.frame(0).1);
        if test && frames.count() > 1 {
            let (seq, _) = frames.frame(0);
            self.note(format!(
                "test #{seq}: drop for a queue; late_run {} queued_run {} retest_run {} futile {} tested {} latency {}..{} edge {}",
                self.late_run,
                self.queued_run,
                self.retest_run(),
                self.futile,
                self.tested,
                self.display.floor(refresh_ns),
                self.display.upper(),
                self.display.edge(),
            ));
            frames.drop_frame(0, Dropped::Superseded);
            self.late_run = 0;
            if self.tested {
                self.futile = self.futile.saturating_add(1);
            }
            self.tested = true;
            self.queued_run = 0;
            self.tested_took_ns = self.took_ns;
            self.since_test = 0;
            self.probe = true;
            test = false;
        }
        self.overdue(now_ns);
        let busy = self.busy_ns();
        // Which refresh a frame takes from the one before is judged on where
        // the frames before are most likely shown: judged on the refreshes
        // they are sure of, a frame would be held for a newer one past its
        // own refresh's moment whenever the latency's bounds are wide.
        let likely_busy = self.likely_busy_ns();
        // A frame committed now goes to the display no sooner than its commit's margin.
        let soonest = now_ns + commit_margin(refresh);
        // Newest first: a frame is kept only if the refresh it is sure of
        // comes before the soonest the next kept one can have. Where the
        // latency leaves the newer frame's refresh one of two, the newer is
        // shown: where it lands then narrows the bounds.
        let mut next_soonest = u64::MAX;
        let mut i = frames.count();
        while i > 0 {
            i -= 1;
            let at = frames.frame(i).1.at_ns.max(soonest);
            let shows = self.display.show(at, likely_busy, refresh);
            // (Within most of a point of the grid: on a panel of ticks the
            // newer one is shown a tick later at the soonest only if this one
            // is not, as the panel's refreshes come a refresh apart.)
            let grid = self.display.grid(refresh);
            if next_soonest != u64::MAX && shows + grid - grid / 4 > next_soonest {
                frames.drop_frame(i, Dropped::Superseded);
                continue;
            }
            let (_, schedule) = frames.frame(i);
            next_soonest = if contends(schedule, refresh) {
                self.display
                    .soonest(at, refresh)
                    .max(self.display.show(0, likely_busy, refresh))
            } else {
                self.planned(at, likely_busy)
            };
        }
        let (seq, schedule) = frames.frame(0);
        let at = schedule.at_ns.max(soonest);
        let shows = self.display.show(at, busy, refresh);
        let likely = self.likely_show(at, likely_busy);
        // A frame not yet here that could take this refresh: hold the frame
        // to the refresh's last moment, so the newer one is shown if it comes.
        let newer_may_take = frames.count() == 1
            && !self.probe
            && (test || {
                let next_at = schedule.next_at(now_ns).max(soonest);
                let next_shows = if contends(schedule, refresh) {
                    self.display.soonest(next_at, refresh)
                } else {
                    self.planned(next_at, 0)
                };
                likely + refresh - refresh / 4 > next_shows
            });
        // Held only for the refresh its own time gives it: one that now has
        // passed the moment for is not waited for, since each wait would
        // only find the next refresh's moment ahead. A refresh already held
        // for keeps its moment: the newer frame that came for it is committed
        // then, not held for one newer still.
        let held = if self.holding != 0 && self.holding < likely {
            self.holding
        } else {
            likely
        };
        let deadline = self.display.deadline(held, refresh);
        let own_time = likely == self.likely_show(schedule.at_ns, likely_busy);
        // A frame given up to a queue test waits for the next frame, to which
        // it gives its refresh, until that frame's own time: the next tick's.
        // A game that has stopped presenting sends none, and the frame is
        // shown then.
        if test {
            let next = schedule.next_at(0);
            if now_ns < next {
                return Next::Wait { until_ns: next };
            }
        }
        if newer_may_take && own_time && now_ns < deadline {
            self.holding = held;
            return Next::Wait { until_ns: deadline };
        }
        self.holding = 0;
        // A frame held to a later refresh than its own by those ahead of it
        // is handed a time inside that refresh; any other keeps its own.
        // So is one the latency's variance leaves one of two refreshes: at
        // its own time it would make the sooner now and then, and the frame
        // after it would find its refresh taken.
        let own = self.display.likely(at, refresh);
        let likely = self.edge_side(at, likely);
        // On a panel of ticks, where the latency varies a frame at its own
        // time may make the tick before its planned one now and then, which
        // shows it a tick early and the frame after it a tick late: it is
        // handed a time inside its tick.
        let ticked = self.display.grid_ns != 0 && self.display.varies();
        let at_ns = if likely > own + self.display.grid(refresh) / 2 || ticked {
            self.display.request(schedule.at_ns, likely, refresh)
        } else {
            schedule.at_ns
        };
        // Its own time, or when it came if later: a frame held here for a
        // refresh is not late for it.
        let own_ns = schedule.at_ns.max(self.seen.1);
        let schedule = ClockSchedule { at_ns, ..schedule };
        frames.retime(0, schedule);
        Next::Present(Present {
            seq,
            schedule,
            expect_ns: shows,
            own_ns,
        })
    }

    /// [`Self::next`] on a panel of ticks ([`ticks`]).
    ///
    /// Each frame is meant for a tick chosen by its own time, and handed a
    /// time inside the tick before. A frame the next waiting one leaves no
    /// refresh for gives way to it, and one the frame before holds past the
    /// band of leads gives way to the next, so the frames after it come at a
    /// lead the band allows.
    fn next_ticked(&mut self, frames: &mut impl WaitingFrames, now_ns: u64) -> Next {
        let refresh = self.refresh_ns;
        let soonest = now_ns + commit_margin(refresh);
        let busy = self.busy_ns();
        let (tick, _) = self.ticks.parts();
        let not_before = if busy == 0 {
            0
        } else {
            self.ticks.up(busy + refresh - tick / 4)
        };
        // Each tick goes to the newest frame that can make it: the oldest
        // gives way while the next could be shown on the tick it would take,
        // behind the frames before, or sooner.
        while frames.count() > 1 {
            let first = self
                .ticks
                .target(frames.frame(0).1.at_ns, soonest)
                .max(not_before);
            if self.ticks.target(frames.frame(1).1.at_ns, soonest) > first {
                break;
            }
            frames.drop_frame(0, Dropped::Superseded);
        }
        let (seq, schedule) = frames.frame(0);
        let own = schedule.at_ns;
        let chosen = self.ticks.target(own, soonest);
        let target = if chosen < not_before {
            not_before
        } else {
            chosen
        };
        // The first tick a frame of the most latency seen makes.
        let slot = self.ticks.up(own + self.ticks.latency());
        if target > chosen && self.ticks.behind(own, target) && target > slot + tick {
            // Held past the band by the frames before (a frame shown late, or
            // a clock a hair faster than the panel's), more than a tick past
            // its slot: the next frame takes its place, once it comes or its
            // own time passes, and those after come at a lead the band allows.
            // Within a tick of its slot it keeps the later tick, a tick of
            // latency, where giving way shows a frame twice.
            if frames.count() > 1 {
                self.note(format!(
                    "tick slip #{seq}: lead {} us past the band, gives way",
                    (target - own) / 1000
                ));
                frames.drop_frame(0, Dropped::Superseded);
                return self.next_ticked(frames, now_ns);
            }
            let next = schedule.next_at(0);
            if now_ns < next {
                return Next::Wait { until_ns: next };
            }
        }
        // A frame not yet here that could take this tick: hold the frame to
        // the last commit that makes the tick, so the newer is shown if it
        // comes (a game catching up after a stall sends them back to back).
        if frames.count() == 1 {
            // (The tick it had when first seen: one chosen afresh as time
            // passes moves on, and the frame would wait for good.)
            let first = self
                .ticks
                .target(own, self.seen.1 + commit_margin(refresh))
                .max(not_before);
            let deadline = ticks::Ticks::deadline(first, commit_margin(refresh));
            // Until the next frame's own time, as it was when this one came:
            // one not there by then is not coming soon (a stall, or the last).
            let next_own = schedule.next_at(self.seen.1);
            let until = deadline.min(next_own);
            if now_ns < until && self.ticks.target(next_own, soonest) <= target {
                return Next::Wait { until_ns: until };
            }
        }
        let (_, lead_before) = self.ticks.parts();
        self.ticks.keep(own, target);
        let (_, lead) = self.ticks.parts();
        if lead.abs_diff(lead_before) >= tick / 2 {
            self.note(format!(
                "tick lead #{seq}: {} -> {} us",
                lead_before / 1000,
                lead / 1000
            ));
        }
        let at_ns = self.ticks.request(target).max(own);
        let own_ns = own.max(self.seen.1);
        let schedule = ClockSchedule { at_ns, ..schedule };
        frames.retime(0, schedule);
        Next::Present(Present {
            seq,
            schedule,
            expect_ns: target,
            own_ns,
        })
    }

    /// The ticks follow a frame shown at `shown_ns`, the one before at `previous_ns`.
    ///
    /// The schedule starts once the display model has seen frames on ticks
    /// ([`Display::place`]). A frame shown a tick or more late right a
    /// refresh after the one before was held by it, and the frames after keep
    /// its lead. [`ticks::OFF_TICKS_LIMIT`] in a row shown off the ticks show
    /// a display that refreshes for each frame: the frames go back to the
    /// grid of refreshes, for good.
    fn follow_ticks(&mut self, frame: &Followed, previous_ns: u64, shown_ns: u64) {
        let grid = if self.display.grid_ns != 0 {
            self.display.grid_ns
        } else if self.adaptive {
            return;
        } else {
            self.refresh_ns
        };
        if !self.ticks.known() {
            self.ticks = ticks::Ticks::new(grid, shown_ns, frame.own_ns);
            return;
        }
        if self.ticks.observe(shown_ns) {
            self.note(format!(
                "not ticks #{}: {} frames in a row shown off the ticks",
                frame.seq,
                ticks::OFF_TICKS_LIMIT
            ));
            self.ticks = ticks::Ticks::NONE;
            self.display.grid_ns = 0;
            self.display.tick_ns = 0;
            return;
        }
        if frame.expect_ns == 0 || !frame.on_tick {
            return;
        }
        // A frame aimed half a tick before its target lands on it whatever
        // error of under half a tick the latency thought has: one on another
        // tick resyncs it by half a tick, unless the frame before held it.
        let late = shown_ns >= frame.expect_ns + grid / 2;
        if late && previous_ns != 0 && shown_ns < previous_ns + self.refresh_ns + grid / 2 {
            self.ticks.held(frame.own_ns, shown_ns);
        } else if late {
            self.note(format!(
                "tick late #{}: latency {} us -> {} us",
                frame.seq,
                self.ticks.latency() / 1000,
                (self.ticks.latency() + grid / 2) / 1000
            ));
            self.ticks.late();
        } else if shown_ns + grid / 2 <= frame.expect_ns {
            self.note(format!(
                "tick early #{}: latency {} us -> {} us",
                frame.seq,
                self.ticks.latency() / 1000,
                self.ticks.latency().saturating_sub(grid / 2) / 1000
            ));
            self.ticks.early();
        }
    }

    /// The presenter committed `present` at `now_ns`.
    ///
    /// `Some` when its presented handler is to report when the display
    /// showed it ([`Self::shown`]): a clocked frame on a display of known rate.
    pub fn committed(&mut self, present: &Present, now_ns: u64) -> Option<Watch> {
        if !present.schedule.clocked() || self.refresh_ns == 0 {
            return None;
        }
        if self.len == FOLLOWED {
            self.forget_oldest();
        }
        // Behind the frames committed since it was chosen, as the display
        // has since shown them.
        self.overdue(now_ns);
        let busy = self.busy_ns();
        // (On a panel of ticks the target is chosen behind the frames
        // before already: [`Self::next_ticked`].)
        let expect_ns = if present.expect_ns == 0 || busy == 0 || self.ticks.known() {
            present.expect_ns
        } else {
            present
                .expect_ns
                .max(self.display.show(0, busy, self.refresh_ns))
        };
        let request_ns = present.schedule.at_ns.max(now_ns);
        let likely_ns = if present.expect_ns == 0 {
            0
        } else {
            self.likely_show(request_ns, self.likely_busy_ns())
        };
        let slot = (self.head + self.len) % FOLLOWED;
        self.followed[slot] = Followed {
            seq: present.seq,
            request_ns,
            expect_ns,
            likely_ns,
            exact: present.schedule.at_ns >= now_ns + EXACT_AHEAD_NS,
            own_ns: present.own_ns,
            on_tick: self.ticks.known(),
        };
        self.len += 1;
        self.probe = false;
        Some(Watch { seq: present.seq })
    }

    /// The display showed the frame `watch` follows at `shown_ns` (`presentedTime`; 0: never).
    ///
    /// Its GPU work was done at `ready_ns` (0: unknown).
    ///
    /// A frame goes to the display at its time or when its work is done,
    /// whichever is later: one whose work ran late is measured from then, or
    /// it would read as a display that much slower.
    pub fn shown(&mut self, watch: &Watch, shown_ns: u64, ready_ns: u64) {
        let Some(frame) = self.take_followed(watch.seq) else {
            return;
        };
        if shown_ns == 0 {
            return;
        }
        let refresh = self.refresh_ns;
        let request_ns = frame.request_ns.max(ready_ns);
        let (latency_before, edge_before) = (self.display.latency_ns, self.display.edge());
        let (grid_before, most_before) = (self.display.grid_ns, self.display.most_ns);
        let previous_ns = self.last_shown_ns;
        self.display.learn(
            request_ns,
            frame.exact,
            self.since_test <= PROBE_FRAMES,
            self.last_shown_ns,
            shown_ns,
            refresh,
        );
        self.follow_ticks(&frame, previous_ns, shown_ns);
        // A frame shown no later than its request: the display showed it on a
        // refresh before the time it was handed.
        if shown_ns <= request_ns {
            self.note(format!(
                "early #{}: shown {} us before its request ({} us before its own time), {} us after the frame before; plan {} us; commit-to-request {} us; exact {} grid {}",
                watch.seq,
                (request_ns - shown_ns) / 1000,
                frame.own_ns.saturating_sub(shown_ns) / 1000,
                shown_ns.saturating_sub(previous_ns) / 1000,
                i128::from(frame.expect_ns) / 1000 - i128::from(shown_ns) / 1000,
                i128::from(frame.request_ns) / 1000 - i128::from(ready_ns) / 1000,
                frame.exact,
                self.display.grid_ns,
            ));
        }
        // A frame shown a point of the grid or more past the one planned for it.
        if self.adaptive
            && frame.expect_ns != 0
            && shown_ns > frame.expect_ns + self.display.grid(refresh) / 2
        {
            self.note(format!(
                "past plan #{}: shown {} us past plan, {} us after its request, {} us after the frame before; exact {} free {} grid {} most {}",
                watch.seq,
                (shown_ns - frame.expect_ns) / 1000,
                shown_ns.saturating_sub(request_ns) / 1000,
                shown_ns.saturating_sub(previous_ns) / 1000,
                frame.exact,
                self.display.free(),
                self.display.grid_ns,
                self.display.most_ns,
            ));
        }
        if self.display.grid_ns != grid_before || self.display.most_ns != most_before {
            self.note(format!(
                "grid #{}: {} (was {}), most {} (was {})",
                watch.seq, self.display.grid_ns, grid_before, self.display.most_ns, most_before
            ));
        }
        if self.display.latency_ns != latency_before || self.display.edge() != edge_before {
            self.note(format!(
                "latency #{}: {}..{} (was upper {} edge {}), edge {}",
                watch.seq,
                self.display.floor(refresh),
                self.display.upper(),
                latency_before,
                edge_before,
                self.display.edge(),
            ));
        }
        let late_before = self.late_run;
        // Shown late, the refresh after the frame ahead: that frame, not the
        // latency, may have held it. On a fixed display a frame whose time
        // falls just past a refresh is shown as late on its own, so there it
        // counts only if it was committed before the frame ahead was shown
        // (to the slack its report's jitter takes).
        //
        // On a panel of ticks frames are handed times well inside their tick,
        // and one a tick later than planned keeps the frames after it a tick
        // later (no two refreshes come sooner than a refresh apart): that
        // costs a tick of latency, where catching up costs a frame. Only a
        // frame shown a refresh later than planned counts.
        let ticked = self.display.grid_ns != 0;
        let held = self.last_shown_ns != 0
            && if ticked {
                frame.expect_ns != 0
                    && shown_ns >= frame.expect_ns + refresh - self.display.grid_ns / 2
            } else {
                shown_ns >= request_ns + refresh / 4
                    && (self.adaptive || request_ns <= self.last_shown_ns + slack(refresh))
            }
            && shown_ns <= self.last_shown_ns + refresh + refresh / 2;
        self.last_shown_ns = shown_ns;
        if held {
            self.late_run = self.late_run.saturating_add(1);
        } else {
            self.late_run = 0;
        }
        // The soonest any frame has been shown after its own time bounds the
        // latency from above, and never grows as the model's bound can: a frame
        // with none ahead of it is shown on the first refresh that far after
        // its own time, and one shown half a refresh past that refresh was
        // held by a queue, whatever its phase.
        let took_own = shown_ns.saturating_sub(frame.own_ns);
        let queued = frame.own_ns != 0 && {
            if took_own < self.soonest_took_ns {
                self.soonest_took_ns = took_own;
            }
            // No sooner than the refresh it was sure of when the latency
            // varies: a frame that variance holds to the next is not queued.
            let sure_took = if self.display.edge() != 0 {
                self.display.upper()
            } else {
                0
            };
            let alone = frame.own_ns
                + if sure_took > self.soonest_took_ns {
                    sure_took
                } else {
                    self.soonest_took_ns
                };
            let alone = if self.display.free() {
                alone
            } else {
                self.display
                    .grid_up(alone.saturating_sub(slack(refresh)), refresh)
            };
            // Half a refresh past it on a fixed display; on a ProMotion
            // panel, more than the tick a frame a hair late is shown after.
            shown_ns >= alone + refresh - self.display.grid(refresh) / 2
        };
        let queued_before = self.queued_run;
        self.queued_run = if queued {
            self.queued_run.saturating_add(1)
        } else {
            0
        };
        if self.late_run == 1 && late_before == 0 || self.late_run == 0 && late_before >= 4 {
            self.note(format!(
                "late #{}: run {} -> {}, took {} queued_run {}",
                watch.seq, late_before, self.late_run, took_own, self.queued_run
            ));
        }
        if self.queued_run == 1 && queued_before == 0
            || self.queued_run == 0 && queued_before >= 4
            || self.queued_run != 0 && self.queued_run.is_multiple_of(120)
        {
            self.note(format!(
                "queued #{}: run {} -> {}, took {} (soonest {}), retest_run {} tested {} futile {}",
                watch.seq,
                queued_before,
                self.queued_run,
                took_own,
                self.soonest_took_ns,
                self.retest_run(),
                self.tested,
                self.futile
            ));
        }
        // A drop that brought the frames right after it a refresh sooner
        // emptied a refresh of a queue, which may be deeper: the next is
        // tested for. (Later frames come sooner for other reasons too.)
        self.since_test = self.since_test.saturating_add(1);
        let emptied =
            self.since_test <= PROBE_FRAMES && took_own + refresh / 2 <= self.tested_took_ns;
        self.took_ns = took_own;
        log::trace!(
            "pacer: #{} shown {} after its time, {} after its request; late {} queued {} tested {} futile {}; latency {}..{} edge {:?} turns {:?}",
            watch.seq,
            took_own,
            shown_ns.saturating_sub(request_ns),
            self.late_run,
            self.queued_run,
            self.tested,
            self.futile,
            self.display.floor(refresh),
            self.display.upper(),
            self.display.edge_ns,
            self.display.edge_flips,
        );
        if self.since_test == PROBE_FRAMES || emptied && self.since_test <= PROBE_FRAMES {
            self.note(format!(
                "test result #{}: {} (took {} vs {} before the drop)",
                watch.seq,
                if emptied {
                    "emptied a refresh"
                } else {
                    "no queue"
                },
                took_own,
                self.tested_took_ns
            ));
        }
        if shown_ns <= request_ns + refresh / 8 || emptied {
            self.tested = false;
            self.futile = 0;
        }
        // The frames committed after it are shown after it, one a refresh:
        // a frame later than expected holds those behind it.
        let mut previous = shown_ns;
        let mut previous_likely = shown_ns;
        for k in 0..self.len {
            let at = (self.head + k) % FOLLOWED;
            let Followed {
                request_ns,
                expect_ns,
                ..
            } = self.followed[at];
            if expect_ns == 0 {
                break;
            }
            // On a panel of ticks a frame keeps its target, but no sooner than
            // a refresh after the frame before.
            let expect_ns = if self.ticks.known() {
                let (tick, _) = self.ticks.parts();
                expect_ns.max(self.ticks.up(previous + refresh - tick / 4))
            } else {
                self.display.show(request_ns, previous, refresh)
            };
            let likely_ns = self.likely_show(request_ns, previous_likely);
            self.followed[at].expect_ns = expect_ns;
            self.followed[at].likely_ns = likely_ns;
            previous = expect_ns;
            previous_likely = likely_ns;
        }
    }

    /// The model, for a simulator's trace.
    #[cfg(test)]
    #[must_use]
    pub fn debug(&self) -> String {
        format!(
            "[anchor {} latency {}..{} busy {} likely {} free {} followed {}]",
            self.display.anchor_ns / 1000,
            self.display.floor(self.refresh_ns),
            self.display.upper(),
            self.busy_ns() / 1000,
            self.likely_busy_ns() / 1000,
            self.display.free(),
            self.len
        ) + &format!(" ticks {:?}", self.ticks.parts())
            + &format!(
                " grid {} most {} late {} tested {} queued {} futile {} took {} edge {:?} {:?}",
                self.display.grid_ns,
                self.display.most_ns,
                self.late_run,
                self.tested,
                self.queued_run,
                self.futile,
                self.took_ns,
                self.display.edge_ns,
                self.display.edge_flips
            )
    }

    /// Whether the frame of `schedule` gives its refresh to the next, to test for a queue.
    ///
    /// A frame shown a refresh late holds every frame after it a refresh
    /// behind where the clock's rate is the display's or faster, on refreshes
    /// as even as any; the reports read as a compositor a refresh slower,
    /// and only a frame fewer tells the two apart. Tested after
    /// [`QUEUE_RUN`] frames in a row ([`QUEUE_RUN_SURE`] where the display is
    /// known to show a frame close to its request) each shown a quarter refresh or more
    /// after its request: on a fixed display, each also committed before the
    /// frame ahead was shown, as there a frame whose time falls just past a
    /// refresh is late on its own; on an adaptive one, once a frame has been
    /// shown within an eighth of a refresh of its request, so the compositor
    /// is not slow. A queue empties at the drop, and the next frame is shown
    /// close to its request; a display that is not queued shows a refresh
    /// twice, and is tested again only after [`RETEST_RUN`] more late frames,
    /// doubled for each such drop in a row, or once a frame is shown close to
    /// its request.
    const fn queue_test(&self, schedule: ClockSchedule) -> bool {
        let refresh = self.refresh_ns;
        !self.display.free()
            && self.late_run
                >= if self.display.latency_ns <= refresh / 8 {
                    QUEUE_RUN_SURE
                } else {
                    QUEUE_RUN
                }
            && (!self.adaptive || self.display.latency_ns <= refresh / 8)
            && schedule.clocked()
            && schedule.period_ns <= refresh + refresh / 8
            && (!self.tested && (self.queued_run != 0 || self.display.edge() == 0)
                || self.queued_run >= self.retest_run())
    }

    /// Late frames in a row after a drop that did not stay done before the next test.
    ///
    /// Frames the latency's variance holds at a refresh's edge look queued
    /// for as long as their time stays there, which at a clock as fast as
    /// the display is for good: tested for seldom.
    const fn retest_run(&self) -> u32 {
        let most = if self.display.edge() != 0 {
            MAX_EDGE_RETEST_DOUBLINGS
        } else {
            MAX_RETEST_DOUBLINGS
        };
        RETEST_RUN
            << if self.futile < most {
                self.futile
            } else {
                most
            }
    }

    /// Whether the pacer knows where the display's refreshes fall and how long frames take.
    const fn modeled(&self) -> bool {
        self.refresh_ns != 0 && self.display.anchor_ns != 0 && self.display.latency_ns != NO_LATENCY
    }

    /// Before the display has shown a frame: the oldest at its time, or a newer one already due.
    fn next_unmodeled(frames: &mut impl WaitingFrames, now_ns: u64) -> Next {
        while frames.count() > 1 && frames.frame(1).1.at_ns <= now_ns {
            frames.drop_frame(0, Dropped::Superseded);
        }
        let (seq, schedule) = frames.frame(0);
        Next::Present(Present {
            seq,
            schedule,
            expect_ns: 0,
            own_ns: 0,
        })
    }

    /// Moves the frames followed whose report is overdue at `now_ns` to refreshes still to come.
    ///
    /// A frame's report comes within [`REPORT_GRACE_NS`] of its refresh, so
    /// one with none that long after it was expected was not shown then: a
    /// frame whose GPU work ran late, or one queued behind it. Neither it nor
    /// those behind it is shown before the refresh after the grace, and a
    /// frame planned behind them as if they were shown on time would take a
    /// refresh a newer frame is due for.
    fn overdue(&mut self, now_ns: u64) {
        let refresh = self.refresh_ns;
        if self.display.free() || refresh == 0 {
            return;
        }
        let Some(earliest) = now_ns.checked_sub(REPORT_GRACE_NS) else {
            return;
        };
        // The first overdue frame is shown no sooner than the refresh after
        // the grace; each frame behind it, a refresh after the one before.
        let mut floor = 0;
        for k in 0..self.len {
            let at = (self.head + k) % FOLLOWED;
            let Followed {
                expect_ns,
                likely_ns,
                ..
            } = self.followed[at];
            if expect_ns == 0 {
                return;
            }
            floor = if floor == 0 {
                if expect_ns >= earliest {
                    return;
                }
                self.display.grid_up(earliest, refresh)
            } else {
                self.display.show(0, floor, refresh)
            };
            if likely_ns >= floor {
                return;
            }
            self.followed[at].expect_ns = expect_ns.max(floor);
            self.followed[at].likely_ns = floor;
        }
    }

    /// When the last frame committed is most likely shown (0: none waits).
    const fn likely_busy_ns(&self) -> u64 {
        if self.len == 0 {
            return self.last_shown_ns;
        }
        let last = &self.followed[(self.head + self.len - 1) % FOLLOWED];
        if last.likely_ns == 0 {
            self.last_shown_ns
        } else {
            last.likely_ns
        }
    }

    /// The refresh a frame at `t` most likely takes, after one most likely shown at `busy_ns`.
    const fn likely_show(&self, t: u64, busy_ns: u64) -> u64 {
        let own = self.display.likely(t, self.refresh_ns);
        if busy_ns == 0 {
            return own;
        }
        let after = self.display.show(0, busy_ns, self.refresh_ns);
        if own > after { own } else { after }
    }

    /// The refresh a frame at `t` is handed, after one most likely shown at `busy_ns`.
    ///
    /// Its likely refresh ([`Self::likely_show`]), or where the latency
    /// varies the one it is sure of ([`Self::edge_side`]): a newer frame
    /// is judged on the refresh it will be handed, as this one is.
    const fn planned(&self, t: u64, busy_ns: u64) -> u64 {
        self.edge_side(t, self.likely_show(t, busy_ns))
    }

    /// `likely`, or the later refresh a frame at `t` is sure of where the latency varies.
    ///
    /// A frame the variance leaves one of two refreshes would make the
    /// sooner now and then at its own time, and the frame after it find its
    /// refresh taken: it is handed the later.
    const fn edge_side(&self, t: u64, likely: u64) -> u64 {
        if !self.display.varies() {
            return likely;
        }
        let sure = self.display.sure(t, self.refresh_ns);
        if sure > likely { sure } else { likely }
    }

    const fn busy_ns(&self) -> u64 {
        if self.len == 0 {
            return self.last_shown_ns;
        }
        let last = &self.followed[(self.head + self.len - 1) % FOLLOWED];
        if last.expect_ns == 0 {
            self.last_shown_ns
        } else {
            last.expect_ns
        }
    }

    /// A display of another refresh starts the model again.
    fn set_refresh(&mut self, refresh_ns: u64, adaptive: bool) {
        if refresh_ns == self.refresh_ns && adaptive == self.adaptive {
            return;
        }
        self.refresh_ns = refresh_ns;
        self.adaptive = adaptive;
        self.late_run = 0;
        self.tested = false;
        self.futile = 0;
        self.queued_run = 0;
        self.soonest_took_ns = u64::MAX;
        self.took_ns = 0;
        self.since_test = PROBE_FRAMES + 1;
        self.probe = false;
        self.display = Display::UNKNOWN;
        self.ticks = ticks::Ticks::NONE;
        if adaptive {
            self.display.tick_ns = adaptive_grid(refresh_ns);
        }
        self.last_shown_ns = 0;
        for k in 0..self.len {
            self.followed[(self.head + k) % FOLLOWED].expect_ns = 0;
        }
    }

    /// Take frame `seq` off the frames followed, with every older one whose report never came.
    const fn take_followed(&mut self, seq: u64) -> Option<Followed> {
        while self.len > 0 {
            let head = &mut self.followed[self.head];
            if head.seq > seq {
                return None;
            }
            let frame = core::mem::replace(head, Followed::EMPTY);
            self.head = (self.head + 1) % FOLLOWED;
            self.len -= 1;
            if frame.seq == seq {
                return Some(frame);
            }
        }
        None
    }

    /// Stop following the oldest frame: more were committed than are followed.
    const fn forget_oldest(&mut self) {
        self.followed[self.head] = Followed::EMPTY;
        self.head = (self.head + 1) % FOLLOWED;
        self.len -= 1;
    }
}

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
mod ticks;
