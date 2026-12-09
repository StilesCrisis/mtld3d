//! Frame pacing under a present clock: which clocked frames the display shows, and when.
//!
//! `Present` returns on a clock of its own ([`crate::present_clock`]), so
//! nothing here paces the game: each frame names the time it is shown
//! ([`ClockSchedule`]), the display shows what it has a refresh for, and the
//! game's rendering never waits for the display. This module makes every
//! choice the presenter makes for those frames and nothing else: it reads
//! no clock, touches no Metal object and keeps no atomics. The presenter
//! hands it the frames waiting ([`WaitingFrames`]), the time and the
//! display's refresh, and the events "committed", "shown at" and "present
//! took", and does what [`PresentPacer`] decides.
//!
//! * The presenter takes a drawable first, then a frame, and presents it at
//!   its time, oldest first, an older frame giving way once a newer one is
//!   already due. Which refresh shows a frame then follows the clock, not how
//!   long the frame took, and the queue between the game and the display is
//!   never deeper than the drawable pool.
//! * A frame is also dropped when no newer one is waiting if the display has
//!   no refresh for it ([`surplus_frame`]), at any rate: on a display slower
//!   than the clock by design, and on one at its rate when a game catching up
//!   after a hitch sends frames faster than the display shows them. The
//!   display shows one frame a refresh, so each such frame presented would
//!   hold every frame after it a refresh late, and a game at the display's
//!   rate never lets that queue empty.
//! * On a display slower than the clock a frame is also dropped to empty a
//!   queue of presents that stays full ([`drains`]). A game held to the
//!   display's rate never has two frames waiting, so nothing else would ever
//!   drop one and the queue would stay full.
//! * On a display that shows every frame of the clock, a frame is dropped
//!   when the frames reaching the screen show a queue anyway ([`LateQueue`]):
//!   at once when two frames in a row reach it a refresh later after their
//!   times than the one before, and once an interval while frames keep
//!   reaching it over a refresh and a half after their time.
//!
//! A frame is shown a fixed headroom after the tick its `Present` returned
//! on, room for its GPU work, or, for a `Present` later than that, the same
//! headroom after the first later tick it leaves time for
//! ([`ClockSchedule::for_frame`]); on a display with refreshes between the
//! ticks, the headroom after it came, or dropped when that leaves no refresh
//! before the next tick's frame ([`ClockSchedule::for_display`]).
//!
//! The headroom is fixed at [`HEADROOM_NS`], no more than the clock's queue,
//! `queue frames` periods, where a frame would be shown after the next ones.
//! Too little and frames finish after their time, so the display drops or
//! holds them; too much only adds latency. A fixed time keeps the latency on
//! screen the same from the first frame to the last, where a game's own
//! timing offset can absorb it, and leaves no slow frame or change of scene a
//! way to move it.

use mtld3d_shared::frame_metadata::PresentSchedule;

/// The headroom: 6.25 ms after the tick.
///
/// Three quarters of a 120 Hz period and three eighths of a 60 Hz one. All
/// but the rarest frames of a game that keeps to either rate finish inside
/// it, those rendered at 1920x1080 included, and a frame shown a fraction
/// of a refresh after its tick adds little latency.
pub const HEADROOM_NS: u64 = 6_250_000;

/// At most one frame is dropped to empty the display's queue in this long.
const DRAIN_INTERVAL_NS: u64 = 1_000_000_000;

/// Frames in a row shown late ([`shown_late`]) before one is dropped: a quarter second at 120 Hz.
const LATE_RUN: u32 = 30;

/// The longest a drop that left frames as late as before puts off the next ([`next_interval`]).
const MAX_LATE_DRAIN_INTERVAL_NS: u64 = 32 * DRAIN_INTERVAL_NS;

/// Drops in a row that left frames as late, after which none is tried until frames are on time.
const MAX_FUTILE_DROPS: u32 = 3;

/// Frames after one that missed its tick in which a queue that deepened is laid to it.
const HITCH_FRAMES: u32 = 4;

/// No frame shown before: the late queue's offsets start here.
const NO_OFFSET: u64 = u64::MAX;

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

/// When the frame `wire` describes is shown, `headroom_ns` after its tick.
///
/// Or, when its `Present` came later than the tick plus the headroom, on the
/// first of the clock's later ticks plus the headroom that is at least the
/// headroom after the `Present`: a time already past would leave the frame
/// overdue before its GPU work is done. Keeping that time on the clock's
/// grid of ticks keeps it a whole number of periods from every other frame's,
/// as the display's refreshes are at the clock's rate, so a frame of a game
/// catching up after a hitch either takes a refresh no other frame has or
/// shares one with the frame on its tick, and the presenter drops the one
/// that has none ([`surplus_frame`]). Times between two ticks would leave
/// which refresh shows the frame to the display's phase, which the presenter
/// does not know.
#[must_use]
pub const fn shown_at(wire: &PresentSchedule, headroom_ns: u64) -> u64 {
    let on_tick = wire.tick_ns + headroom_ns;
    if on_tick > wire.presented_ns {
        return on_tick;
    }
    let earliest = wire.presented_ns + headroom_ns;
    if wire.period_ns == 0 {
        return earliest;
    }
    on_tick + (earliest - on_tick).div_ceil(wire.period_ns) * wire.period_ns
}

/// When a clocked frame is shown, its tick, and the period of the clock that named it.
///
/// `at_ns` and `tick` are on the host clock, `at_ns` handed to
/// `presentDrawable atTime:`; all 0 for a frame no present clock paces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockSchedule {
    pub at_ns: u64,
    /// The time a display with refreshes between ticks shows the frame at.
    ///
    /// For a `Present` later than its tick plus the headroom, the headroom
    /// after it came ([`Self::for_display`]); otherwise `at_ns`.
    pub arrived_ns: u64,
    /// The tick its `Present` returned on, host-clock nanoseconds.
    pub tick: u64,
    pub period_ns: u64,
}

impl ClockSchedule {
    /// No present clock: the frame is presented as soon as it is finished.
    pub const NONE: Self = Self {
        at_ns: 0,
        arrived_ns: 0,
        tick: 0,
        period_ns: 0,
    };

    /// When the frame `wire` describes is shown: [`headroom_for`] after its tick ([`shown_at`]).
    #[must_use]
    pub const fn for_frame(wire: &PresentSchedule) -> Self {
        let at_ns = shown_at(wire, headroom_for(wire));
        Self {
            at_ns,
            arrived_ns: if wire.tick_ns + headroom_for(wire) > wire.presented_ns {
                at_ns
            } else {
                wire.presented_ns + headroom_for(wire)
            },
            tick: wire.tick_ns,
            period_ns: wire.period_ns,
        }
    }

    /// The frame's time on a display refreshing every `refresh_ns` (`None`: no refresh of its own).
    ///
    /// A late `Present`'s time is on the clock's grid of ticks ([`shown_at`]),
    /// right for a display at the clock's rate, which has no refresh between
    /// two ticks. A display with two or more refreshes a tick has refreshes
    /// between them for a frame of a game catching up: there the frame keeps
    /// the time it came at plus the headroom, since on the next tick it would
    /// take the time of the newer frame due there, which the presenter would
    /// then drop. A frame whose time leaves less than a refresh before that
    /// tick's would share a refresh with the newer frame, depending on where
    /// the display's refreshes fall, which the presenter does not know: it is
    /// dropped (`None`), so the newer one is shown on its own time. A time
    /// already chosen is kept (`arrived_ns` is then `at_ns`).
    #[must_use]
    pub const fn for_display(self, refresh_ns: u64) -> Option<Self> {
        let room = refresh_ns != 0 && self.period_ns + refresh_ns / 100 >= 2 * refresh_ns;
        if !room || self.arrived_ns >= self.at_ns {
            return Some(self);
        }
        if self.arrived_ns + refresh_ns > self.at_ns {
            return None;
        }
        Some(Self {
            at_ns: self.arrived_ns,
            ..self
        })
    }

    /// Whether a present clock paces the frame.
    #[must_use]
    pub const fn clocked(self) -> bool {
        self.at_ns != 0
    }

    /// Whether the frame is shown on a later tick than its own: its `Present` was late.
    #[must_use]
    pub const fn caught_up(self) -> bool {
        self.at_ns > self.tick.saturating_add(HEADROOM_NS)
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
    /// The display's queue showed a frame waiting behind another ([`LateQueue`]).
    LateQueue,
    /// Its time left no refresh before the next tick's frame ([`ClockSchedule::for_display`]).
    Crowded,
    /// A newer frame was already due.
    GaveWay,
    /// The display has no refresh for it ([`surplus_frame`]).
    Surplus,
    /// A display slower than the clock keeps a queue of presents full ([`drains`]).
    Drained,
}

/// The frame the presenter commits: the oldest waiting, at its time.
pub struct Present {
    pub seq: u64,
    pub schedule: ClockSchedule,
    /// It missed its time: shown on a later tick ([`ClockSchedule::caught_up`]), or committed late.
    pub hitch: bool,
}

/// What the presented handler of a committed frame reports back ([`PresentPacer::shown`]).
pub struct Watch {
    seq: u64,
    due_ns: u64,
    refresh_ns: u64,
    period_ns: u64,
    hitch: bool,
}

/// The pacing of one device's clocked frames: what its choices remember between presents.
///
/// The presenter owns one per device and holds it in a lock that the
/// handlers of committed frames take briefly to report what the display and
/// the GPU did.
pub struct PresentPacer {
    /// The first refresh no frame presented has taken ([`next_free`]; 0: none was presented).
    free_ns: u64,
    /// How long the last present to finish took, from its commit.
    last_present_ns: u64,
    /// When a frame was last dropped to empty the display's queue (0: never).
    last_drain_ns: u64,
    /// The frames shown late, and the drops that empty the display's queue.
    late: LateQueue,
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
            free_ns: 0,
            last_present_ns: 0,
            last_drain_ns: 0,
            late: LateQueue::new(),
        }
    }

    /// Before a drawable is taken: whether the oldest waiting frame is dropped for a late queue.
    ///
    /// Only a clocked frame on a display that shows every frame of the clock,
    /// its refresh known: a slower one drops its own ([`Self::choose`]). A
    /// newer frame already due takes nothing out of the display's queue: the
    /// older gives way to it anyway. Asked before a drawable is taken, so the
    /// drop leaves the pool as it was.
    pub fn drop_for_late_queue(
        &mut self,
        frames: &mut impl WaitingFrames,
        now_ns: u64,
        refresh_ns: u64,
    ) -> bool {
        if frames.count() == 0 {
            return false;
        }
        let newer_due = frames.count() > 1 && frames.frame(1).1.at_ns <= now_ns;
        let (seq, schedule) = frames.frame(0);
        let drops = refresh_ns != 0
            && schedule.clocked()
            && slow_present_ns(schedule.period_ns, refresh_ns).is_none()
            && !newer_due
            && self.late.drains(seq, now_ns);
        if drops {
            frames.drop_frame(0, Dropped::LateQueue);
        }
        drops
    }

    /// With a drawable: the frame to present, after dropping those the display cannot show.
    ///
    /// Each frame is timed for the display ([`ClockSchedule::for_display`]),
    /// the crowded dropped. Frames are presented at their times, in order: an
    /// older one gives way only once a newer frame is already due, as it could
    /// no longer be shown at its own time. A frame no clock timed (one queued
    /// before a `Reset` took the device to the clock) gives way to any newer
    /// one. The oldest left is dropped when the display has no refresh for it
    /// ([`surplus_frame`]), or, only on a display slower than the clock
    /// ([`slow_present_ns`]), to empty a queue of presents ([`drains`]).
    /// `None`: nothing to present, the drawable goes back unused.
    pub fn choose(
        &mut self,
        frames: &mut impl WaitingFrames,
        now_ns: u64,
        refresh_ns: u64,
    ) -> Option<Present> {
        let mut k = 0;
        while k < frames.count() {
            if let Some(schedule) = frames.frame(k).1.for_display(refresh_ns) {
                frames.retime(k, schedule);
                k += 1;
            } else {
                frames.drop_frame(k, Dropped::Crowded);
            }
        }
        while frames.count() > 1 {
            let next_due = frames.frame(1).1.at_ns;
            if frames.frame(0).1.clocked() && next_due > now_ns {
                break;
            }
            frames.drop_frame(0, Dropped::GaveWay);
        }
        if frames.count() == 0 {
            return None;
        }
        let (seq, schedule) = frames.frame(0);
        if schedule.clocked() {
            if surplus_frame(schedule, self.free_ns, refresh_ns) {
                frames.drop_frame(0, Dropped::Surplus);
                return None;
            }
            if let Some(slow_ns) = slow_present_ns(schedule.period_ns, refresh_ns) {
                let drain = Drain {
                    now: now_ns,
                    due: schedule.at_ns,
                    last_present: self.last_present_ns,
                    dropped_at: self.last_drain_ns,
                };
                if drains(&drain, schedule.period_ns, slow_ns) {
                    self.last_drain_ns = now_ns;
                    frames.drop_frame(0, Dropped::Drained);
                    return None;
                }
            }
        }
        Some(Present {
            seq,
            schedule,
            hitch: schedule.caught_up() || now_ns > schedule.at_ns,
        })
    }

    /// The presenter committed `present` for a display refreshing every `refresh_ns`.
    ///
    /// The frame takes its refresh ([`next_free`]). `Some` when its presented
    /// handler is to report when the display showed it ([`Self::shown`]): a
    /// clocked frame on a display of known rate that shows every frame of the
    /// clock. A display slower than the clock shows its frames late by design,
    /// so there the run of late frames is forgotten instead.
    pub const fn committed(&mut self, present: &Present, refresh_ns: u64) -> Option<Watch> {
        let schedule = present.schedule;
        self.free_ns = next_free(schedule.at_ns, self.free_ns, refresh_ns);
        if !schedule.clocked() || refresh_ns == 0 {
            return None;
        }
        if slow_present_ns(schedule.period_ns, refresh_ns).is_some() {
            self.late.forget_run();
            return None;
        }
        Some(Watch {
            seq: present.seq,
            due_ns: schedule.at_ns,
            refresh_ns,
            period_ns: schedule.period_ns,
            hitch: present.hitch,
        })
    }

    /// The display showed the frame `watch` follows at `shown_ns` (`presentedTime`; 0: never).
    ///
    /// A drawable never shown says nothing about the queue.
    pub fn shown(&mut self, watch: &Watch, shown_ns: u64) {
        if shown_ns == 0 {
            return;
        }
        self.late.note_frame(
            watch.seq,
            &ShownFrame {
                due_ns: watch.due_ns,
                shown_ns,
                refresh_ns: watch.refresh_ns,
                period_ns: watch.period_ns,
                hitch: watch.hitch,
            },
        );
    }

    /// A present finished on the GPU `took_ns` after its commit.
    pub const fn present_took(&mut self, took_ns: u64) {
        self.last_present_ns = took_ns;
    }
}

/// Whether a frame due at `due_ns` and shown at `shown_ns` reached the screen late.
///
/// Later than a refresh and a half after its time: a frame with nothing
/// ahead of it in the display's queue is shown on the first refresh its
/// time and its GPU work allow, within a refresh of its time, and one waiting
/// behind a frame the display still has to show takes a refresh more.
const fn shown_late(due_ns: u64, shown_ns: u64, refresh_ns: u64) -> bool {
    shown_ns > due_ns.saturating_add(refresh_ns / 2 * 3)
}

/// A frame the display showed, as the late queue judges it.
struct ShownFrame {
    /// Its time, handed to `presentDrawable atTime:`.
    due_ns: u64,
    /// When the display showed it (`presentedTime`).
    shown_ns: u64,
    refresh_ns: u64,
    /// The period of the clock that timed it.
    period_ns: u64,
    /// It missed its time: shown on a later tick ([`ClockSchedule::caught_up`]), or committed late.
    hitch: bool,
}

/// Whether the display's phase alone can show a frame a refresh later than the one before.
///
/// On a display a little faster than the clock (119.982 Hz on a 120 Hz
/// panel), each frame reaches the screen a little sooner after its time than
/// the one before, until one would come sooner than the display can show it
/// and goes a refresh later instead: the display shows a frame twice, and no
/// queue is behind it. That happens only after a frame shown about as soon
/// after its time as any (`floor_ns`, the least seen). A display as fast as
/// the clock or slower never does it: its frames reach the screen later after
/// their times, not sooner.
const fn phase_wraps(prev_ns: u64, floor_ns: u64, refresh_ns: u64, period_ns: u64) -> bool {
    period_ns > refresh_ns + refresh_ns / 10_000
        && prev_ns <= floor_ns.saturating_add(refresh_ns / 8)
}

/// Whether a frame shown `offset_ns` after its time waited a refresh behind another.
///
/// `prev_ns` is how long after its own time the frame before it was shown.
///
/// A display at the clock's rate shows each frame the same time after its
/// time as the one before, give or take its slow drift, so a frame a refresh
/// later than that waited behind one the display still had to show. A frame
/// shortly after one that missed its tick (`after_hitch`) is judged so even
/// where the display's phase could also explain it ([`phase_wraps`]), since
/// that is how a queue forms.
const fn queue_deepened(
    prev_ns: u64,
    offset_ns: u64,
    floor_ns: u64,
    frame: &ShownFrame,
    after_hitch: bool,
) -> bool {
    frame.refresh_ns != 0
        && prev_ns != NO_OFFSET
        && offset_ns >= prev_ns.saturating_add(frame.refresh_ns / 4 * 3)
        && (after_hitch || !phase_wraps(prev_ns, floor_ns, frame.refresh_ns, frame.period_ns))
}

/// What the choice to drop a frame for a late display queue goes by.
struct LateDrain {
    /// Frames shown late in a row.
    run: u32,
    /// Drops in a row that left frames as late as before.
    futile: u32,
    now_ns: u64,
    /// When a frame was last dropped for it (0: never).
    dropped_at_ns: u64,
    /// How long a drop waits after the one before ([`next_interval`]).
    interval_ns: u64,
}

/// Whether a frame is dropped to take one out of the display's queue.
///
/// The last [`LATE_RUN`] frames shown were all late, no frame was dropped
/// for it in the last interval, and the drops before it did not all leave
/// frames as late ([`MAX_FUTILE_DROPS`]): a latency no drop shortens (a
/// compositor's, or a panel held below its rate) costs a few frames, not
/// one every interval for as long as it lasts.
const fn late_queue_drains(drain: &LateDrain) -> bool {
    drain.run >= LATE_RUN
        && drain.futile < MAX_FUTILE_DROPS
        && (drain.dropped_at_ns == 0
            || drain.now_ns.saturating_sub(drain.dropped_at_ns) >= drain.interval_ns)
}

/// How long the next drop for a late queue waits, after one that left the next frame `still_late`.
///
/// A drop that helped keeps the wait at a second, for the frames a long
/// burst queued. One that did not doubles it, up to
/// [`MAX_LATE_DRAIN_INTERVAL_NS`].
const fn next_interval(interval_ns: u64, still_late: bool) -> u64 {
    if !still_late {
        return DRAIN_INTERVAL_NS;
    }
    let doubled = interval_ns.saturating_mul(2);
    if doubled < MAX_LATE_DRAIN_INTERVAL_NS {
        doubled
    } else {
        MAX_LATE_DRAIN_INTERVAL_NS
    }
}

/// What dropping frames to empty a display's late queue keeps, between presents.
///
/// Presented handlers count the runs of late and on-time frames; the
/// presenter reads them, drops, and records the drop. Two things call for a
/// drop. A queue that deepened ([`queue_deepened`]): two frames in a row a
/// refresh later after their times than the frame before them, which drops
/// one at once. And a run of [`LATE_RUN`] frames shown late ([`shown_late`]),
/// at most once an interval, for a queue deeper than that.
struct LateQueue {
    /// Frames shown late in a row, as their presented handlers ran.
    run: u32,
    /// Frames on time in a row, by what judges the last drop; [`LATE_RUN`] of them clear `futile`.
    on_time: u32,
    /// Drops in a row whose next frame was still late.
    futile: u32,
    /// When a frame was last dropped for it (0: never).
    dropped_at_ns: u64,
    /// How long a drop waits after the one before ([`next_interval`]).
    interval_ns: u64,
    /// The frame last dropped, until the first frame shown after it judges the drop (0: none).
    judged_after: u64,
    /// The least time from a frame's time to the screen seen ([`NO_OFFSET`]: none yet).
    floor_ns: u64,
    /// The last frame's time to the screen ([`NO_OFFSET`]: none yet).
    last_ns: u64,
    /// The refresh the times to the screen were seen at; another starts them again.
    refresh_ns: u64,
    /// Frames still to be shown of the [`HITCH_FRAMES`] after one that missed its tick.
    hitch_left: u32,
    /// The time to the screen before a frame a refresh later, until the next confirms it.
    ///
    /// [`NO_OFFSET`]: none waiting.
    deepened_from_ns: u64,
    /// A drop owed to a queue that deepened (0: none).
    ///
    /// The time to the screen at or past which the frame after the drop is
    /// still late.
    owed_ns: u64,
    /// What judges the frame after the last drop: `owed_ns`, or [`NO_OFFSET`]: [`shown_late`].
    judge_from_ns: u64,
}

impl LateQueue {
    const fn new() -> Self {
        Self {
            run: 0,
            on_time: 0,
            futile: 0,
            dropped_at_ns: 0,
            interval_ns: DRAIN_INTERVAL_NS,
            judged_after: 0,
            floor_ns: NO_OFFSET,
            last_ns: NO_OFFSET,
            refresh_ns: 0,
            hitch_left: 0,
            deepened_from_ns: NO_OFFSET,
            owed_ns: 0,
            judge_from_ns: NO_OFFSET,
        }
    }

    /// Count frame `seq` the display showed as `frame` says, and owe a drop if the queue deepened.
    fn note_frame(&mut self, seq: u64, frame: &ShownFrame) {
        let offset = frame.shown_ns.saturating_sub(frame.due_ns);
        if self.refresh_ns != frame.refresh_ns {
            self.refresh_ns = frame.refresh_ns;
            self.floor_ns = NO_OFFSET;
            self.last_ns = NO_OFFSET;
            self.deepened_from_ns = NO_OFFSET;
            self.judge_from_ns = NO_OFFSET;
        }
        let prev = core::mem::replace(&mut self.last_ns, offset);
        self.floor_ns = self.floor_ns.min(offset);
        let floor = self.floor_ns;
        let after_hitch = if frame.hitch {
            self.hitch_left = HITCH_FRAMES;
            true
        } else if let Some(left) = self.hitch_left.checked_sub(1) {
            self.hitch_left = left;
            true
        } else {
            false
        };
        // A frame a refresh later than the one before is confirmed by the
        // next: one frame late on its own (its GPU work late for its
        // refresh) leaves the next on time where no queue holds it.
        let from = core::mem::replace(&mut self.deepened_from_ns, NO_OFFSET);
        let deep_ns = from.saturating_add(frame.refresh_ns / 4 * 3);
        if from != NO_OFFSET && offset >= deep_ns {
            self.owed_ns = deep_ns.max(1);
        } else if queue_deepened(prev, offset, floor, frame, after_hitch) {
            self.deepened_from_ns = prev;
        }
        let late = shown_late(frame.due_ns, frame.shown_ns, frame.refresh_ns);
        let still_late = if self.judge_from_ns == NO_OFFSET {
            late
        } else {
            offset >= self.judge_from_ns
        };
        self.note(seq, late, still_late);
    }

    /// Count frame `seq`, shown `late` or not, and judge the last drop by the first frame after it.
    #[cfg(test)]
    const fn note_shown(&mut self, seq: u64, late: bool) {
        self.note(seq, late, late);
    }

    /// Count frame `seq`, shown `late` or not, and judge the last drop by `still_late`.
    ///
    /// `still_late` is late by what the last drop is judged by, which also
    /// decides the run of frames on time that lets drops be tried again.
    const fn note(&mut self, seq: u64, late: bool, still_late: bool) {
        if late {
            self.run = self.run.saturating_add(1);
        } else {
            self.run = 0;
        }
        if still_late {
            self.on_time = 0;
        } else {
            self.on_time = self.on_time.saturating_add(1);
            if self.on_time >= LATE_RUN {
                self.futile = 0;
            }
        }
        if self.judged_after != 0 && seq > self.judged_after {
            self.judged_after = 0;
            self.interval_ns = next_interval(self.interval_ns, still_late);
            if still_late {
                self.futile = self.futile.saturating_add(1);
            }
        }
    }

    /// Forget the frames counted so far: they were shown on a display that drops its own.
    const fn forget_run(&mut self) {
        self.run = 0;
        self.on_time = 0;
    }

    /// Whether the presenter drops frame `seq` at `now_ns`; recorded as the last drop when it does.
    ///
    /// A drop owed to a queue that deepened goes at once, unless drops in a
    /// row have left frames as late ([`MAX_FUTILE_DROPS`]).
    const fn drains(&mut self, seq: u64, now_ns: u64) -> bool {
        let owed = core::mem::replace(&mut self.owed_ns, 0);
        if owed != 0 && self.futile < MAX_FUTILE_DROPS {
            self.record_drop(seq, now_ns, owed);
            return true;
        }
        if !late_queue_drains(&LateDrain {
            run: self.run,
            futile: self.futile,
            now_ns,
            dropped_at_ns: self.dropped_at_ns,
            interval_ns: self.interval_ns,
        }) {
            return false;
        }
        self.record_drop(seq, now_ns, NO_OFFSET);
        true
    }

    /// Record frame `seq` dropped at `now_ns`, the frame after it judged by `judge_from_ns`.
    const fn record_drop(&mut self, seq: u64, now_ns: u64, judge_from_ns: u64) {
        self.run = 0;
        self.dropped_at_ns = now_ns;
        self.judge_from_ns = judge_from_ns;
        self.judged_after = seq;
    }
}

/// The least time a present takes when it waits for a display slower than the clock.
///
/// Three quarters of a refresh; `None` on a display that shows every frame of
/// the clock (a clock period of at least that), or of an unknown rate.
const fn slow_present_ns(period_ns: u64, refresh_ns: u64) -> Option<u64> {
    let slow = refresh_ns / 4 * 3;
    if period_ns < slow { Some(slow) } else { None }
}

/// Whether the display has no refresh for the frame due at `due_ns`.
///
/// The frames already presented have every refresh before `free_ns`
/// ([`next_free`]; 0: none was presented), and the frame is due more than a
/// quarter of a refresh before that. A time further ahead than any frame
/// claims belongs to a clock since begun again, and drops nothing.
const fn surplus(due_ns: u64, free_ns: u64, refresh_ns: u64) -> bool {
    due_ns + refresh_ns / 4 < free_ns && free_ns - due_ns <= 2 * refresh_ns
}

/// Whether the clocked frame `schedule` names has no refresh of its own, at any display rate.
///
/// [`surplus`] against the refreshes the frames already presented have
/// taken. A display slower than the clock has no refresh for some of its
/// frames by design. One at the clock's rate has a refresh for every tick,
/// but a frame shown from when its `Present` came, not from its tick (a game
/// catching up after a hitch), can fall in a refresh another frame already
/// took: presented anyway, it waits a refresh in the display's queue, and
/// the display, showing one frame a refresh, holds every frame after it a
/// refresh past its own. Frames on their ticks are a period apart, so none of
/// them is ever surplus where the display is as fast as the clock.
const fn surplus_frame(schedule: ClockSchedule, free_ns: u64, refresh_ns: u64) -> bool {
    surplus(schedule.at_ns, free_ns, refresh_ns)
}

/// The first refresh free once the frame due at `due_ns` takes the one at `free_ns`.
///
/// Counted on from the refresh, not from the frame, so a frame a little late
/// for its refresh does not cost the next one its own; one more than half a
/// refresh late (or the first) starts the count again.
const fn next_free(due_ns: u64, free_ns: u64, refresh_ns: u64) -> u64 {
    if due_ns > free_ns + refresh_ns / 2 || free_ns > due_ns + 2 * refresh_ns {
        due_ns + refresh_ns
    } else {
        free_ns + refresh_ns
    }
}

/// What the choice to drop a frame to empty the display's queue goes by, in nanoseconds.
struct Drain {
    now: u64,
    due: u64,
    /// How long the last present to finish took, from its commit.
    last_present: u64,
    /// When a frame was last dropped for it (0: never).
    dropped_at: u64,
}

/// Whether the frame is dropped so that the display's queue of presents empties by one.
///
/// Presents take about a refresh to finish only while one ahead of them waits
/// for the display, and the frame is then late by more than half a clock
/// period. A lone frame that is merely late, or a game drawing at the
/// display's rate on time, does not count.
const fn drains(drain: &Drain, period_ns: u64, slow_ns: u64) -> bool {
    drain.last_present >= slow_ns
        && drain.now > drain.due.saturating_add(period_ns / 2)
        && (drain.dropped_at == 0
            || drain.now.saturating_sub(drain.dropped_at) >= DRAIN_INTERVAL_NS)
}

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
