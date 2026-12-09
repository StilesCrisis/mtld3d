//! The presenter's decisions and bookkeeping, without a device where possible.
//!
//! `Inner` is built by hand with null handles: a packet's `Drop` and a slot's
//! `Drop` both accept a null, so no Metal object is ever touched. The tests
//! that need a queue skip when the machine has no Metal device.

use std::{
    sync::{Arc, atomic::Ordering},
    thread,
    time::Duration,
};

use mtld3d_shared::{
    frame_metadata::PresentSchedule,
    mtl::{PresentDebugFlags, PresentUpscale},
    mtl_handle::{CAMetalLayerKind, MTLCommandQueueKind, MTLTextureKind},
};
use objc2_metal::MTLPixelFormat;

use super::*;

/// The minimum present duration of the paced presents these tests note.
const PACING: Duration = Duration::from_millis(16);

fn packet(seq: u64, slot: Option<usize>) -> PresentPacket {
    PresentPacket {
        seq,
        source: MetalHandle::<MTLTextureKind>::NULL,
        source_size: (640, 480),
        layer: MetalHandle::<CAMetalLayerKind>::NULL,
        slot,
        view: 0,
        mark: None,
        schedule: ClockSchedule::NONE,
        ready_at: Instant::now(),
    }
}

fn slot(reader: u64) -> Slot {
    Slot {
        texture: MetalHandle::<MTLTextureKind>::NULL,
        width: 640,
        height: 480,
        format: MTLPixelFormat::BGRA8Unorm,
        reader,
        shown: 0,
    }
}

fn empty_inner() -> Inner {
    Inner {
        pending: VecDeque::new(),
        committed_present_seq: 0,
        presented_seq: 0,
        flags: PresenterFlags::empty(),
        slots: [const { None }; SNAPSHOT_SLOTS],
        unreported_drawable_wait_ns: 0,
        gate: None,
    }
}

fn state_with(inner: Inner) -> Arc<PresentState> {
    Arc::new(PresentState {
        inner: Mutex::new(inner),
        submit_cv: Condvar::new(),
        presenter_cv: Condvar::new(),
        present_retired: AtomicU64::new(0),
        thread: Mutex::new(None),
        stalled: AtomicBool::new(false),
        present_occluded: false,
        frame_signal: Arc::new(FrameSignal::new()),
        clock: OnceLock::new(),
    })
}

/// The record owns the queue's only retain, so its thread runs on a live queue.
///
/// `create_command_queue` hands the retain to the record and keeps no copy,
/// and the presenter thread retains the queue again at start. Without the
/// record's retain this is a use after free that a loaded machine turns into
/// a crash at thread start.
#[test]
fn a_record_keeps_the_queue_alive_for_its_thread() {
    use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice};
    let Some(device) = MTLCreateSystemDefaultDevice() else {
        eprintln!("MTLCreateSystemDefaultDevice returned nil, skipping");
        return;
    };
    let queue = device
        .newCommandQueue()
        .expect("a queue on the default device");
    // SAFETY: the raw address carries this retain, which the record adopts
    // and releases when it drops at the end of this test.
    let handle =
        unsafe { MetalHandle::<MTLCommandQueueKind>::new(Retained::into_raw(queue) as u64) };
    let record = DeviceRecord::new(
        handle,
        None,
        PresentDebugFlags::empty(),
        PresentUpscale::MetalFx,
    );
    assert!(spawn(&record), "the presenter thread starts");
    stop_and_join(record.present());
}

/// `debug.presentOccluded` reaches the state the presenter reads, and nothing else sets it.
#[test]
fn present_occluded_comes_from_the_queue_flags_alone() {
    assert!(!PresentState::new(None, PresentDebugFlags::empty()).present_occluded);
    assert!(PresentState::new(None, PresentDebugFlags::PRESENT_OCCLUDED).present_occluded);
}

/// A handle round-trips to its record, and only the destroying caller ends it.
///
/// `borrow` hands out a reference without consuming the handle's own, so a
/// thunk that resolves a device leaves the record live for the next one;
/// `consume` takes that last reference back.
#[test]
fn a_record_handle_round_trips_and_only_consume_ends_it() {
    let record = DeviceRecord::new(
        MetalHandle::<MTLCommandQueueKind>::NULL,
        None,
        PresentDebugFlags::empty(),
        PresentUpscale::MetalFx,
    );
    let handle = Arc::clone(&record).into_handle();
    {
        // SAFETY: the handle came from `into_handle` above and has not been
        // consumed.
        let borrowed = unsafe { DeviceRecord::borrow(handle) }.expect("the record is live");
        assert!(Arc::ptr_eq(&borrowed, &record), "the same record");
    }
    // SAFETY: as above, and nothing names the handle after this.
    let consumed = unsafe { DeviceRecord::consume(handle) }.expect("the record is live");
    assert!(Arc::ptr_eq(&consumed, &record));
    drop(consumed);
    assert_eq!(
        Arc::strong_count(&record),
        1,
        "the handle's reference is gone"
    );
}

#[test]
fn a_present_bearing_submit_waits_for_the_packet_on_the_back_buffer() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, None));
    assert_eq!(decide(&inner, true), Decision::Wait(5));
}

#[test]
fn a_no_present_submit_snapshots_instead_of_waiting() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, None));
    assert_eq!(decide(&inner, false), Decision::Snapshot(5));
}

#[test]
fn a_retargeted_packet_still_paces_a_present_bearing_submit() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, Some(0)));
    assert_eq!(
        decide(&inner, true),
        Decision::Wait(5),
        "the queue stays one deep whatever the pending present reads"
    );
    assert_eq!(
        decide(&inner, false),
        Decision::Proceed,
        "a partial frame conflicts with nothing once the present reads a copy"
    );
    inner.flags.insert(PresenterFlags::HURRY);
    assert_eq!(
        decide(&inner, true),
        Decision::Proceed,
        "nor does a hurried one"
    );
    assert_eq!(
        decide(&empty_inner(), true),
        Decision::Proceed,
        "nothing pending"
    );
}

#[test]
fn a_submit_waits_for_the_newest_pending_present() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, Some(0)));
    inner.pending.push_back(packet(6, None));
    assert_eq!(decide(&inner, true), Decision::Wait(6));
    assert_eq!(decide(&inner, false), Decision::Snapshot(6));
}

#[test]
fn hurry_turns_a_wait_into_a_snapshot_and_stop_into_nothing() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, None));
    inner.flags.insert(PresenterFlags::HURRY);
    assert_eq!(decide(&inner, true), Decision::Snapshot(5));
    inner.flags.remove(PresenterFlags::HURRY);
    assert_eq!(decide(&inner, true), Decision::Wait(5), "the level cleared");
    inner.flags.insert(PresenterFlags::STOP);
    assert_eq!(
        decide(&inner, true),
        Decision::Proceed,
        "a stopping presenter drops every packet, so nothing reads the back buffer"
    );
}

#[test]
fn slots_prefer_free_then_the_oldest_reader() {
    let mut inner = empty_inner();
    assert_eq!(choose_slot(&inner), SlotChoice::Free(0), "never allocated");
    inner.slots[0] = Some(slot(5));
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(1),
        "slot 0 busy, slot 1 unallocated"
    );
    inner.slots[1] = Some(slot(6));
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(2),
        "slots 0 and 1 busy, slot 2 unallocated"
    );
    inner.slots[2] = Some(slot(7));
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(3),
        "slots 0 to 2 busy, slot 3 unallocated"
    );
    inner.slots[3] = Some(slot(8));
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(4),
        "slots 0 to 3 busy, slot 4 unallocated"
    );
    inner.slots[4] = Some(slot(9));
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Busy(0),
        "all busy: the oldest reader"
    );
    inner.committed_present_seq = 5;
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(0),
        "reader 5 committed frees slot 0"
    );
    inner.committed_present_seq = 8;
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(0),
        "the first free one wins"
    );
}

/// A slot the clocked present of sequence `shown` read last.
fn presented_slot(shown: u64) -> Slot {
    let mut slot = slot(0);
    slot.shown = shown;
    slot
}

#[test]
fn the_clock_copy_takes_the_free_slot_presented_longest_ago() {
    let mut inner = empty_inner();
    assert_eq!(
        clock::free_slot(&inner),
        Some(0),
        "none allocated: the first"
    );
    inner.slots[0] = Some(presented_slot(9));
    inner.slots[1] = Some(presented_slot(7));
    inner.slots[2] = Some(presented_slot(8));
    inner.slots[3] = Some(presented_slot(10));
    assert_eq!(
        clock::free_slot(&inner),
        Some(1),
        "the oldest present, not the first free slot"
    );
    inner.pending.push_back(packet(11, Some(1)));
    assert_eq!(
        clock::free_slot(&inner),
        Some(2),
        "a slot a waiting frame reads is not free"
    );
    inner.slots[3] = None;
    assert_eq!(
        clock::free_slot(&inner),
        Some(3),
        "a slot never presented counts as the oldest"
    );
    for (seq, slot) in [(12, 0), (13, 2), (14, 3)] {
        inner.pending.push_back(packet(seq, Some(slot)));
    }
    assert_eq!(
        clock::free_slot(&inner),
        None,
        "every slot read by a waiting frame"
    );
}

/// The period of a 119.98 Hz clock (a 285.5 MHz pixel clock over 2080 x 1144) and a 60 Hz refresh.
const CLOCK_120_NS: u64 = 8_334_570;
const REFRESH_60_NS: u64 = 16_666_667;

#[test]
fn only_a_display_slower_than_the_clock_has_surplus_frames() {
    assert_eq!(
        clock::slow_present_ns(CLOCK_120_NS, REFRESH_60_NS),
        Some(12_499_998)
    );
    assert_eq!(
        clock::slow_present_ns(CLOCK_120_NS, 8_333_333),
        None,
        "120 Hz"
    );
    assert_eq!(
        clock::slow_present_ns(REFRESH_60_NS, REFRESH_60_NS),
        None,
        "a 60 Hz clock on a 60 Hz display"
    );
    assert_eq!(
        clock::slow_present_ns(CLOCK_120_NS, 0),
        None,
        "unknown rate"
    );
}

/// Which of the frames due at these microseconds are presented on a 60 Hz display.
fn presented(due_us: impl Iterator<Item = u64>) -> Vec<bool> {
    let mut free = 0;
    due_us
        .map(|us| {
            let due = 1_000_000_000 + us * 1000;
            let shown = !clock::surplus(due, free, REFRESH_60_NS);
            if shown {
                free = clock::next_free(due, free, REFRESH_60_NS);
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
    assert!(!clock::surplus(5, 0, REFRESH_60_NS), "the first frame");
    assert!(
        !clock::surplus(1_000, 10 * REFRESH_60_NS, REFRESH_60_NS),
        "a clock begun again must not drop every frame"
    );
    assert_eq!(
        clock::next_free(1_000, 10 * REFRESH_60_NS, REFRESH_60_NS),
        1_000 + REFRESH_60_NS
    );
}

#[test]
fn a_full_queue_drains_by_one_frame_a_second() {
    const MS: u64 = 1_000_000;
    let slow = clock::slow_present_ns(CLOCK_120_NS, REFRESH_60_NS).expect("a slower display");
    // Presents take a refresh, and frames commit 8 ms past their time.
    let full = || clock::Drain {
        now: 5_008 * MS,
        due: 5_000 * MS,
        last_present: 16_600_000,
        dropped_at: 0,
    };
    let drains = |drain: &clock::Drain| clock::drains(drain, CLOCK_120_NS, slow);
    assert!(drains(&full()));
    assert!(
        !drains(&clock::Drain {
            last_present: 3 * MS,
            ..full()
        }),
        "presents that finish promptly"
    );
    assert!(
        !drains(&clock::Drain {
            now: 5_002 * MS,
            ..full()
        }),
        "a frame about on time"
    );
    assert!(
        !drains(&clock::Drain {
            dropped_at: 4_500 * MS,
            ..full()
        }),
        "one was dropped half a second ago"
    );
    assert!(drains(&clock::Drain {
        dropped_at: 4_000 * MS,
        ..full()
    }));
}

/// A game on a present clock and a display that shows one committed frame a refresh, simulated.
///
/// The game's `Present` takes ticks as `TickClock` hands them (three frames
/// queued, returning on the tick two before its own, at once when that has
/// passed), and comes a millisecond before its next tick, or 7.2 ms after a
/// `Present` that returned at once, as a game catching up does. The
/// presenter holds three drawables, times each frame for the display
/// ([`ClockSchedule::for_display`]), and decides as `present_frame` does: an
/// older frame gives way to a newer one already due, and a frame with no
/// refresh of its own ([`clock::surplus_frame`]) is dropped. The display
/// shows each committed frame on the first refresh at least [`SIM_LATENCY_NS`]
/// after its time, never two on one refresh, as Core Animation does with
/// `presentDrawable:atTime:`.
struct ClockSim {
    period: u64,
    refresh: u64,
    /// Where the display's refreshes fall: at `phase + m * refresh`.
    phase: u64,
    /// The `Present` whose frame takes this long to make; 0: none.
    hitch_at: usize,
    hitch_ns: u64,
    frames: usize,
}

/// From a frame's time to the refresh the display shows it on, at the least.
const SIM_LATENCY_NS: u64 = 4_000_000;
const SIM_MS: u64 = 1_000_000;

/// One simulated frame: its schedule, and the refresh it was shown on (`None`: dropped).
struct SimFrame {
    schedule: ClockSchedule,
    ready: u64,
    shown: Option<u64>,
}

impl ClockSim {
    /// The first refresh at or after `t`.
    const fn refresh_at(&self, t: u64) -> u64 {
        if t <= self.phase {
            return self.phase;
        }
        self.phase + (t - self.phase).div_ceil(self.refresh) * self.refresh
    }

    /// The refresh a frame due at `at_ns` is shown on with nothing ahead of it.
    const fn slot(&self, at_ns: u64) -> u64 {
        self.refresh_at(at_ns + SIM_LATENCY_NS)
    }

    fn run(&self) -> Vec<SimFrame> {
        let start = 1_000_000_000;
        let tick = |k: u64| start + k * self.period;
        // A small deterministic jitter in the game's wake-ups, -0.6 to +0.9 ms.
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut jitter = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % 1_500_000
        };
        let mut frames = Vec::with_capacity(self.frames);
        let (mut k, mut ret, mut caught) = (0u64, start, false);
        for n in 0..self.frames {
            let (arrival, tick_ns) = if n == 0 {
                (start, start)
            } else {
                let wake = if caught {
                    ret + 7_200_000 + jitter() / 5
                } else {
                    ret + self.period - SIM_MS - 600_000 + jitter()
                };
                let arrival = if n == self.hitch_at {
                    ret + self.hitch_ns
                } else {
                    wake
                };
                k += 1;
                while tick(k) < arrival {
                    k += 1;
                }
                let returns_on = tick(k.saturating_sub(2));
                caught = returns_on < arrival;
                ret = returns_on.max(arrival);
                (arrival, returns_on)
            };
            let schedule = ClockSchedule::for_frame(&PresentSchedule {
                tick_ns,
                presented_ns: arrival,
                period_ns: self.period,
                queue_frames: 3,
                reserved: 0,
            });
            frames.push(SimFrame {
                schedule,
                ready: arrival + 500_000,
                shown: None,
            });
        }
        self.present(&mut frames);
        frames
    }

    /// The presenter and the display, stepped 50 us at a time.
    fn present(&self, frames: &mut [SimFrame]) {
        let mut crowded = vec![false; frames.len()];
        for (f, c) in frames.iter_mut().zip(crowded.iter_mut()) {
            match f.schedule.for_display(self.refresh) {
                Some(schedule) => f.schedule = schedule,
                None => *c = true,
            }
        }
        let mut pending = VecDeque::new();
        let mut committed: Vec<usize> = Vec::new();
        let (mut next, mut free, mut last_shown) = (0, 0, 0);
        let end = frames.last().map_or(0, |f| f.ready) + 100 * SIM_MS;
        let mut t = frames[0].ready;
        while t < end {
            while next < frames.len() && frames[next].ready <= t {
                if !crowded[next] {
                    pending.push_back(next);
                }
                next += 1;
            }
            loop {
                // A drawable is free once a later frame has replaced its own on screen.
                let in_use = committed
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| {
                        !committed[i + 1..]
                            .iter()
                            .any(|&j| frames[j].shown.is_some_and(|s| s <= t))
                    })
                    .count();
                if pending.is_empty() || in_use >= 3 {
                    break;
                }
                while pending.len() > 1 && frames[pending[1]].schedule.at_ns <= t {
                    pending.pop_front();
                }
                let front = pending.pop_front().expect("one is waiting");
                let schedule = frames[front].schedule;
                if clock::surplus_frame(schedule, free, self.refresh) {
                    continue;
                }
                let shown = self
                    .refresh_at(schedule.at_ns.max(t) + SIM_LATENCY_NS)
                    .max(last_shown + self.refresh);
                frames[front].shown = Some(shown);
                last_shown = shown;
                free = clock::next_free(schedule.at_ns, free, self.refresh);
                committed.push(front);
                if committed.len() > 8 {
                    committed.remove(0);
                }
            }
            t += 50_000;
        }
    }
}

/// The frames from `from` on that are on their ticks but dropped or shown after their slots.
fn off_slot(sim: &ClockSim, frames: &[SimFrame], from: usize) -> Vec<(usize, Option<u64>)> {
    frames
        .iter()
        .enumerate()
        .skip(from)
        .filter(|(_, f)| f.schedule.at_ns == f.schedule.tick + headroom::HEADROOM_NS)
        .filter_map(|(n, f)| {
            let slot = sim.slot(f.schedule.at_ns);
            match f.shown {
                Some(shown) if shown == slot => None,
                Some(shown) => Some((n, Some(shown.saturating_sub(slot) / 1000))),
                None => Some((n, None)),
            }
        })
        .collect()
}

/// The clock's period and the display's refresh: TDJ's 119.982 Hz on 120 Hz, and 60 Hz on 60 Hz.
const AT_RATE: [(u64, u64); 2] = [(CLOCK_120_NS, 8_333_333), (16_666_666, 16_666_666)];

/// After a hitch at the display's rate, the frames that lost their refresh are dropped, not queued.
///
/// The catch-up frames after it come 7.2 ms apart, tighter than the
/// display's refresh, so every one shown would hold each frame after it a
/// refresh past its slot. No frame on its tick is shown after its slot, and
/// from the second after the catch-up none is dropped, at every phase of the
/// display.
#[test]
fn frames_after_a_hitch_at_the_display_rate_keep_their_slots() {
    for (period, refresh) in AT_RATE {
        for hitch_ticks in [1, 5] {
            for phase_step in 0..8 {
                let sim = ClockSim {
                    period,
                    refresh,
                    phase: refresh * phase_step / 8,
                    hitch_at: 200,
                    hitch_ns: period * hitch_ticks + period * 87 / 100,
                    frames: 400,
                };
                let frames = sim.run();
                let first_on_tick = (sim.hitch_at..frames.len())
                    .find(|&n| {
                        let s = frames[n].schedule;
                        s.at_ns == s.tick + headroom::HEADROOM_NS
                    })
                    .expect("the game catches up");
                assert!(
                    first_on_tick < sim.hitch_at + 12,
                    "{period}/{refresh}: caught up at {first_on_tick}"
                );
                assert!(
                    off_slot(&sim, &frames[..sim.hitch_at], 60).is_empty(),
                    "on their slots before the hitch"
                );
                // The first frame on its tick can share its refresh with
                // the last caught-up frame, and one of them is dropped; none
                // shown is ever after its slot.
                let late: Vec<_> = off_slot(&sim, &frames, sim.hitch_at)
                    .into_iter()
                    .filter(|&(n, shown)| shown.is_some() || n > first_on_tick)
                    .collect();
                assert!(
                    late.is_empty(),
                    "{period} ns clock, {refresh} ns refresh, {hitch_ticks}-tick hitch, phase \
                     {phase_step}/8: frames off their slots (frame, us after slot) {:?}",
                    &late[..late.len().min(6)]
                );
            }
        }
    }
}

/// A game on time at the display's rate never has a frame dropped, through the clock's drift.
///
/// 70 s at 119.982 Hz on 120 Hz takes the clock's phase across a whole
/// refresh once, where the display shows one frame twice.
#[test]
fn frames_on_time_at_the_display_rate_are_never_dropped() {
    for (period, refresh) in AT_RATE {
        for phase_step in [0, 3, 6] {
            let sim = ClockSim {
                period,
                refresh,
                phase: refresh * phase_step / 8,
                hitch_at: 0,
                hitch_ns: 0,
                frames: usize::try_from(70_000_000_000 / period).expect("small"),
            };
            let frames = sim.run();
            assert!(
                frames[60..].iter().all(|f| {
                    f.shown.is_some() && f.schedule.at_ns == f.schedule.tick + headroom::HEADROOM_NS
                }),
                "{period}/{refresh} phase {phase_step}: every frame on its tick and shown"
            );
            let late = off_slot(&sim, &frames, 60);
            assert!(
                late.is_empty(),
                "{period}/{refresh} phase {phase_step}: {} frames off their slots, first {:?}",
                late.len(),
                &late[..late.len().min(6)]
            );
        }
    }
}

/// At a half or a quarter of the display's rate, each frame holds the screen as long, hitch or not.
///
/// 60 or 30 Hz on 120 Hz: two or four refreshes a frame.
///
/// The display has refreshes between the clock's ticks. After a 1- or 5-tick
/// hitch, a catch-up frame keeps its own time ([`ClockSchedule::for_display`])
/// and is shown on a refresh between ticks, or, with less than a refresh left
/// before the next tick's frame, is dropped so that frame is shown on its own
/// time. Every frame on its tick is shown on its slot, and from the first
/// frame back on its tick each shown frame follows the one before by exactly
/// the clock's period, at every phase of the display.
#[test]
fn a_clock_a_whole_fraction_of_the_display_rate_shows_each_frame_as_long() {
    const REFRESH_120_NS: u64 = 8_333_333;
    for refreshes in [2, 4] {
        let period = REFRESH_120_NS * refreshes;
        for hitch_ticks in [0, 1, 5] {
            for phase_step in 0..8 {
                let sim = ClockSim {
                    period,
                    refresh: REFRESH_120_NS,
                    phase: REFRESH_120_NS * phase_step / 8,
                    hitch_at: if hitch_ticks == 0 { 0 } else { 200 },
                    hitch_ns: period * hitch_ticks + period * 87 / 100,
                    frames: 400,
                };
                let frames = sim.run();
                let what = format!(
                    "1/{refreshes} of the display's rate, {hitch_ticks}-tick hitch, phase {phase_step}/8"
                );
                let late = off_slot(&sim, &frames, 60);
                assert!(
                    late.is_empty(),
                    "{what}: frames on their ticks off their slots (frame, us after slot) {:?}",
                    &late[..late.len().min(6)]
                );
                let on_tick =
                    |f: &SimFrame| f.schedule.at_ns == f.schedule.tick + headroom::HEADROOM_NS;
                let from = sim.hitch_at.max(60);
                let back = (from..frames.len())
                    .find(|&n| frames[n..].iter().all(on_tick))
                    .expect("the game catches up");
                assert!(back < from + 12, "{what}: back on its ticks at {back}");
                let gaps: Vec<u64> = frames[back..]
                    .windows(2)
                    .map(|w| w[1].shown.expect("shown") - w[0].shown.expect("shown"))
                    .collect();
                assert!(
                    gaps.iter().all(|&g| g == period),
                    "{what}: gaps other than the period {:?}",
                    gaps.iter()
                        .filter(|&&g| g != period)
                        .take(6)
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}

/// A frame is late once it reaches the screen over a refresh and a half after its time.
#[test]
fn a_frame_a_refresh_and_a_half_past_its_time_was_shown_late() {
    const REFRESH_120_NS: u64 = 8_333_333;
    let due = 1_000_000_000;
    assert!(
        !clock::shown_late(due, due + 3_000_000, REFRESH_120_NS),
        "on its refresh"
    );
    assert!(
        !clock::shown_late(due, due + 12_000_000, REFRESH_120_NS),
        "a refresh after its time, as the clock's phase drifts against the panel's"
    );
    assert!(
        clock::shown_late(due, due + 15_900_000, REFRESH_120_NS),
        "behind a frame the display still had to show"
    );
    assert!(
        !clock::shown_late(due, due - 1_000_000, REFRESH_120_NS),
        "early"
    );
}

/// A run of late frames drops one, at most once an interval, and not after futile drops.
#[test]
fn a_late_queue_drains_after_a_run_of_late_frames() {
    const S: u64 = 1_000_000_000;
    let due = || clock::LateDrain {
        run: clock::LATE_RUN,
        futile: 0,
        now_ns: 10 * S,
        dropped_at_ns: 0,
        interval_ns: S,
    };
    assert!(clock::late_queue_drains(&due()));
    assert!(
        !clock::late_queue_drains(&clock::LateDrain {
            run: clock::LATE_RUN - 1,
            ..due()
        }),
        "too short a run"
    );
    assert!(
        !clock::late_queue_drains(&clock::LateDrain {
            dropped_at_ns: 10 * S - S / 2,
            ..due()
        }),
        "within the interval of the last drop"
    );
    assert!(clock::late_queue_drains(&clock::LateDrain {
        dropped_at_ns: 9 * S,
        ..due()
    }));
    assert!(
        !clock::late_queue_drains(&clock::LateDrain {
            futile: clock::MAX_FUTILE_DROPS,
            ..due()
        }),
        "drops in a row that left frames as late"
    );
}

/// A drop that left frames as late doubles the next wait, to a cap; one that helped resets it.
#[test]
fn a_drop_that_did_not_help_waits_longer_for_the_next() {
    const S: u64 = 1_000_000_000;
    assert_eq!(clock::next_interval(S, true), 2 * S);
    assert_eq!(
        clock::next_interval(16 * S, true),
        clock::MAX_LATE_DRAIN_INTERVAL_NS
    );
    assert_eq!(
        clock::next_interval(clock::MAX_LATE_DRAIN_INTERVAL_NS, true),
        clock::MAX_LATE_DRAIN_INTERVAL_NS
    );
    assert_eq!(clock::next_interval(8 * S, false), S);
}

/// Shown frames `from..from + n`, all late or all on time; the sequence after them.
fn note_run(late: &clock::LateQueue, from: u64, n: u32, is_late: bool) -> u64 {
    for seq in from..from + u64::from(n) {
        late.note_shown(seq, is_late);
    }
    from + u64::from(n)
}

/// The late queue counts its runs from presented handlers and judges a drop by the frame after it.
#[test]
fn the_late_queue_counts_a_run_and_judges_its_drops() {
    const S: u64 = 1_000_000_000;
    let late = clock::LateQueue::new();
    let next = note_run(&late, 1, clock::LATE_RUN - 1, true);
    assert!(!late.drains(next, 10 * S), "one frame short of a run");
    late.note_shown(next, false);
    let next = note_run(&late, next + 1, clock::LATE_RUN, true);
    assert!(late.drains(next, 10 * S), "a whole run of late frames");
    assert!(!late.drains(next + 1, 10 * S), "the drop restarted the run");
    // A frame committed before the drop says nothing of it.
    late.note_shown(next - 1, true);
    // The first frame after it, still late: the drop did not help.
    let after = note_run(&late, next + 1, clock::LATE_RUN + 1, true);
    assert!(
        !late.drains(after, 11 * S),
        "a second after a drop that did not help"
    );
    assert!(late.drains(after, 12 * S), "two seconds after it");
    // The first frame after this one on time: the wait is a second again.
    late.note_shown(after + 1, false);
    let next = note_run(&late, after + 2, clock::LATE_RUN, true);
    assert!(late.drains(next, 13 * S));
}

/// Drops that leave frames as late stop until a run of frames is on time again.
#[test]
fn futile_drops_stop_until_frames_are_on_time() {
    let late = clock::LateQueue::new();
    let mut seq = 1;
    let mut now = 10_000_000_000;
    for _ in 0..clock::MAX_FUTILE_DROPS {
        seq = note_run(&late, seq, clock::LATE_RUN, true);
        assert!(late.drains(seq, now));
        // The frame after the drop, and a run behind it: all still late.
        seq = note_run(&late, seq + 1, clock::LATE_RUN, true);
        now += clock::MAX_LATE_DRAIN_INTERVAL_NS;
    }
    assert!(
        !late.drains(seq, now),
        "a latency no drop shortens costs only a few frames"
    );
    // A short spell on time is not enough; a whole run is.
    seq = note_run(&late, seq, clock::LATE_RUN - 1, false);
    seq = note_run(&late, seq, clock::LATE_RUN, true);
    assert!(!late.drains(seq, now));
    seq = note_run(&late, seq, clock::LATE_RUN, false);
    seq = note_run(&late, seq, clock::LATE_RUN, true);
    assert!(late.drains(seq, now), "frames were on time again");
}

/// Frames shown `offsets_us` after their times, from sequence `from`; the sequence after them.
fn note_offsets(
    late: &clock::LateQueue,
    from: u64,
    (period, refresh): (u64, u64),
    offsets_us: &[(u64, bool)],
) -> u64 {
    let mut seq = from;
    for &(offset_us, hitch) in offsets_us {
        let due_ns = 1_000_000_000 + seq * period;
        late.note_frame(
            seq,
            &clock::ShownFrame {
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

/// TDJ's clock on a 120 Hz panel, and a 60 Hz clock on a 60 Hz display.
const TDJ_ON_120: (u64, u64) = (CLOCK_120_NS, 8_333_333);
const SIXTY_ON_60: (u64, u64) = (16_666_666, 16_666_666);

/// A queue a hitch deepened by one frame drops a frame at once, with no run of late frames first.
///
/// Frames on a 120 Hz panel reach it 4.0 to 12.3 ms after their times as the
/// clock's phase drifts, so one held a refresh behind another can still be
/// under a refresh and a half late: 4.0 ms before a hitch, 12.36 ms after.
#[test]
fn a_queue_a_hitch_deepened_drops_a_frame_at_once() {
    const S: u64 = 1_000_000_000;
    let late = clock::LateQueue::new();
    let steady = [(4_000, false); 40];
    let seq = note_offsets(&late, 1, TDJ_ON_120, &steady);
    assert!(!late.drains(seq, 10 * S), "on time");
    let seq = note_offsets(
        &late,
        seq,
        TDJ_ON_120,
        &[(4_000, true), (12_360, false), (12_360, false)],
    );
    assert!(late.drains(seq, 10 * S), "a refresh deeper after a hitch");
    assert!(!late.drains(seq + 1, 10 * S), "one drop for it");
    // The frame after the drop is back on its refresh: the drop helped.
    let seq = note_offsets(&late, seq + 1, TDJ_ON_120, &[(4_000, false); 4]);
    let seq = note_offsets(
        &late,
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
    let late = clock::LateQueue::new();
    let mut offsets = vec![(9_000, false); 40];
    offsets.extend([(25_667, false), (25_667, false)]);
    let seq = note_offsets(&late, 1, SIXTY_ON_60, &offsets);
    assert!(late.drains(seq, 10_000_000_000));
}

/// The clock's phase wrapping a refresh on a slightly faster panel drops nothing.
///
/// 119.982 Hz on 120 Hz: each frame reaches the screen 1.24 us sooner after
/// its time than the last, until one goes a refresh later. The display shows
/// one frame twice then, with no queue behind it.
#[test]
fn the_clock_wrapping_across_a_refresh_drops_nothing() {
    let late = clock::LateQueue::new();
    // From 12.3 ms down to 4.0 ms, then a refresh later.
    let offsets: Vec<(u64, bool)> = (0..6_700)
        .map(|i| (12_300 - i * 124 / 100, false))
        .chain((0..200).map(|i| (12_330 - i * 124 / 100, false)))
        .collect();
    let mut seq = 1;
    for chunk in offsets.chunks(10) {
        seq = note_offsets(&late, seq, TDJ_ON_120, chunk);
        assert!(
            !late.drains(seq, 10_000_000_000 + seq * CLOCK_120_NS),
            "frame {seq}"
        );
    }
}

/// A frame late on its own, with the next on time again, drops nothing; jitter drops nothing.
#[test]
fn one_late_frame_or_jitter_drops_nothing() {
    let late = clock::LateQueue::new();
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
        let seq = note_offsets(&late, 1, (period, refresh), &offsets);
        assert!(!late.drains(seq, 10_000_000_000));
    }
}

/// Drops for a deepened queue that leave frames as late stop after a few.
#[test]
fn futile_drops_for_a_deepened_queue_stop() {
    let late = clock::LateQueue::new();
    let mut seq = note_offsets(&late, 1, TDJ_ON_120, &[(4_000, false); 40]);
    let mut base = 4_000;
    for drop in 0..=clock::MAX_FUTILE_DROPS {
        seq = note_offsets(
            &late,
            seq,
            TDJ_ON_120,
            &[(base, true), (base + 8_340, false), (base + 8_340, false)],
        );
        let dropped = late.drains(seq, 10_000_000_000);
        assert_eq!(dropped, drop < clock::MAX_FUTILE_DROPS, "drop {drop}");
        // A compositor's latency no drop shortens: the frame after is as late.
        base += 8_340;
        seq = note_offsets(&late, seq + 1, TDJ_ON_120, &[(base, false); 2]);
    }
}

/// A packet carries its schedule, and a state makes no clock queue before a clocked frame.
#[test]
fn a_schedule_rides_the_packet_and_marks_it_clocked() {
    let mut clocked = packet(1, None);
    assert!(!clocked.schedule.clocked());
    clocked.set_schedule(ClockSchedule {
        at_ns: 42,
        arrived_ns: 42,
        tick: 40,
        period_ns: CLOCK_120_NS,
    });
    assert!(clocked.schedule.clocked());
    assert_eq!(clocked.schedule.period_ns, CLOCK_120_NS);
    let state = state_with(empty_inner());
    assert!(
        state.clock().is_none(),
        "no clock queue before the first clocked frame"
    );
}

#[test]
fn a_slot_at_another_geometry_is_replaced() {
    let slot = slot(0);
    assert!(slot.matches(640, 480, MTLPixelFormat::BGRA8Unorm));
    assert!(!slot.matches(641, 480, MTLPixelFormat::BGRA8Unorm));
    assert!(!slot.matches(640, 481, MTLPixelFormat::BGRA8Unorm));
    assert!(!slot.matches(640, 480, MTLPixelFormat::RGBA16Float));
}

#[test]
fn a_dropped_packet_frees_its_slot_and_leaves_retirement_alone() {
    let state = state_with(empty_inner());
    let mut inner = state.lock();
    inner.slots[1] = Some(slot(7));
    inner.slots[2] = Some(slot(8));
    inner.slots[3] = Some(slot(9));
    inner.slots[4] = Some(slot(10));
    assert_eq!(choose_slot(&inner), SlotChoice::Free(0));
    inner.slots[0] = Some(slot(6));
    assert_eq!(choose_slot(&inner), SlotChoice::Busy(0));
    drop_packet(&mut inner, packet(7, Some(1)));
    assert_eq!(inner.committed_present_seq, 7, "consumed like a commit");
    assert_eq!(inner.presented_seq, 0, "nothing was committed to the GPU");
    assert_eq!(
        state.present_retired.load(Ordering::Acquire),
        0,
        "no present buffer carries a dropped sequence"
    );
    assert_eq!(
        choose_slot(&inner),
        SlotChoice::Free(0),
        "readers 6 and 7 are at or below the committed sequence"
    );
}

#[test]
fn a_drop_behind_a_committed_present_keeps_its_retirement_pending() {
    let mut inner = empty_inner();
    // Present 5 committed and is still on the GPU; the counter is behind it.
    inner.committed_present_seq = 5;
    inner.presented_seq = 5;
    inner.pending.push_back(packet(6, None));
    let state = state_with(inner);
    state.present_retired.store(4, Ordering::Release);
    drop_front(&state, 6);
    let inner = state.lock();
    assert_eq!(inner.committed_present_seq, 6, "the drop is consumed");
    assert_eq!(
        inner.presented_seq, 5,
        "an idle wait retires the last committed present"
    );
    assert_eq!(
        state.present_retired.load(Ordering::Acquire),
        4,
        "only present 5's completion handler moves the counter"
    );
}

#[test]
fn stop_wakes_a_submit_parked_in_its_wait() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, None));
    let state = state_with(inner);
    let waiter = Arc::clone(&state);
    let worker = thread::spawn(move || {
        let mut inner = waiter.lock();
        let seq = match decide(&inner, true) {
            Decision::Wait(seq) => seq,
            other => panic!("expected a wait, got {other:?}"),
        };
        inner = waiter
            .submit_cv
            .wait_while(inner, |inner| {
                inner.committed_present_seq < seq
                    && !inner
                        .flags
                        .intersects(PresenterFlags::HURRY | PresenterFlags::STOP)
            })
            .unwrap_or_else(PoisonError::into_inner);
        inner.flags
    });
    thread::sleep(Duration::from_millis(20));
    state.lock().flags.insert(PresenterFlags::STOP);
    state.submit_cv.notify_all();
    let flags = worker.join().expect("the waiter returned");
    assert!(flags.contains(PresenterFlags::STOP));
}

#[test]
fn hurry_wakes_a_submit_parked_in_its_wait() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(5, None));
    let state = state_with(inner);
    let waiter = Arc::clone(&state);
    let worker = thread::spawn(move || {
        let inner = waiter.lock();
        let inner = waiter
            .submit_cv
            .wait_while(inner, |inner| {
                inner.committed_present_seq < 5
                    && !inner
                        .flags
                        .intersects(PresenterFlags::HURRY | PresenterFlags::STOP)
            })
            .unwrap_or_else(PoisonError::into_inner);
        decide(&inner, true)
    });
    thread::sleep(Duration::from_millis(20));
    state.lock().flags.insert(PresenterFlags::HURRY);
    state.submit_cv.notify_all();
    assert_eq!(
        worker.join().expect("the waiter returned"),
        Decision::Snapshot(5),
        "a hurried waiter re-decides into a snapshot"
    );
}

#[test]
fn an_idle_wait_returns_once_the_presenter_pops_the_last_packet() {
    let mut inner = empty_inner();
    inner.pending.push_back(packet(3, None));
    let state = state_with(inner);
    let waiter = Arc::clone(&state);
    let worker = thread::spawn(move || {
        let inner = waiter.lock();
        let inner = waiter
            .submit_cv
            .wait_while(inner, |inner| {
                !inner.pending.is_empty() && !inner.flags.contains(PresenterFlags::STOP)
            })
            .unwrap_or_else(PoisonError::into_inner);
        (inner.committed_present_seq, inner.presented_seq)
    });
    thread::sleep(Duration::from_millis(20));
    drop_front(&state, 3);
    assert_eq!(
        worker.join().expect("the waiter returned"),
        (3, 0),
        "the dropped packet is consumed and leaves nothing to retire"
    );
}

#[test]
fn two_devices_keep_their_own_wait_policy() {
    let state_a = state_with(empty_inner());
    let state_b = state_with(empty_inner());
    set_wait_policy(&state_a, PresentWaitPolicy::SnapshotPending);
    assert!(state_a.lock().flags.contains(PresenterFlags::HURRY));
    assert!(
        state_b.lock().flags.is_empty(),
        "the other device is untouched"
    );
    set_wait_policy(&state_a, PresentWaitPolicy::WaitForCommit);
    assert!(state_a.lock().flags.is_empty());
}

/// Each push reports the drawable waits committed since the previous one, once.
///
/// Two presents can commit between two pushes, and two pushes can come
/// without a commit between them: the first case reports both waits, the
/// second reports nothing again. A push to a stopped presenter still takes
/// what it was owed.
#[test]
fn a_push_takes_the_drawable_waits_committed_since_the_last_one() {
    let state = state_with(empty_inner());
    state.lock().note_drawable_wait(3_000);
    state.lock().note_drawable_wait(4_000);
    assert_eq!(push(&state, packet(1, None)), 7_000, "both waits");
    assert_eq!(push(&state, packet(2, None)), 0, "none twice");

    state.lock().note_drawable_wait(5_000);
    state.lock().flags.insert(PresenterFlags::STOP);
    assert_eq!(push(&state, packet(3, None)), 5_000);
    assert_eq!(push(&state, packet(4, None)), 0);
}

/// A packet the presenter drops unpresented resolves its paced mark, so the frame can finish.
#[test]
fn a_dropped_paced_packet_finishes_its_frame() {
    use super::super::submission::RetirementCounter;

    let floor = AtomicU64::new(0);
    let state = state_with(empty_inner());
    // SAFETY: `floor` outlives every use of the signal in this test.
    state
        .frame_signal()
        .attach(unsafe { RetirementCounter::from_address(core::ptr::from_ref(&floor) as u64) });
    let mut paced = packet(4, None);
    paced.set_mark(state.frame_signal().note_submission(4, Some(PACING)));
    state.lock().pending.push_back(paced);
    assert_eq!(
        floor.load(Ordering::Acquire),
        3,
        "the paced present holds the floor"
    );
    drop_front(&state, 4);
    assert_eq!(floor.load(Ordering::Acquire), 4, "the drop resolved it");
}

/// Stopping the presenter, the queue's teardown, ends a frame-latency wait behind it.
#[test]
fn stop_ends_a_frame_latency_wait() {
    use std::sync::mpsc;

    use super::super::{frame_signal::FrameWait, submission::RetirementCounter};

    let floor = AtomicU64::new(0);
    let draw = Arc::new(AtomicU64::new(0));
    let state = state_with(empty_inner());
    // SAFETY: `floor` outlives every use of the signal in this test.
    state
        .frame_signal()
        .attach(unsafe { RetirementCounter::from_address(core::ptr::from_ref(&floor) as u64) });
    let (sender, receiver) = mpsc::channel();
    let waiter = {
        let signal = Arc::clone(state.frame_signal());
        let draw = Arc::clone(&draw);
        thread::spawn(move || {
            // SAFETY: the waiter owns a reference to the atomic it reads.
            let draw = unsafe { RetirementCounter::from_address(Arc::as_ptr(&draw) as u64) };
            let _ =
                sender.send(signal.wait(draw, 2, super::super::frame_signal::PACED_PRESENT_CAP));
        })
    };
    assert!(receiver.recv_timeout(Duration::from_millis(50)).is_err());
    stop_and_join(&state);
    assert_eq!(
        receiver.recv_timeout(Duration::from_secs(5)),
        Ok(FrameWait::Ended)
    );
    waiter.join().unwrap();
}

/// A present dropped unshown releases a paced present whose mark is no longer on a packet.
///
/// The mark of a committed paced present lives in its drawable's presented
/// handler; a covered window or a missing drawable means that handler may
/// not run for as long as the window stays so, and the drop of the next
/// packet has to release it.
#[test]
fn an_unshown_drop_releases_a_committed_paced_present() {
    use super::super::submission::RetirementCounter;

    let floor = AtomicU64::new(0);
    let state = state_with(empty_inner());
    // SAFETY: `floor` outlives every use of the signal in this test.
    state
        .frame_signal()
        .attach(unsafe { RetirementCounter::from_address(core::ptr::from_ref(&floor) as u64) });
    // Committed and handed to its drawable's handler: held outside any packet.
    let committed = state.frame_signal().note_submission(3, Some(PACING));
    let mut next = packet(4, None);
    next.set_mark(state.frame_signal().note_submission(4, Some(PACING)));
    state.lock().pending.push_back(next);
    assert_eq!(
        floor.load(Ordering::Acquire),
        2,
        "both paced presents hold the floor"
    );
    drop_unshown(&state, 4);
    assert_eq!(floor.load(Ordering::Acquire), 4, "the drop released both");
    drop(committed);
}

/// A present into an occluded window is paced by its duration, as one into a shown window is.
///
/// The display enforces the duration only for a window it shows; the
/// presenter holds the rest to it, so the frame-latency bound needs the mark
/// either way. Only a present with no duration at all goes unpaced.
#[test]
fn an_occluded_window_keeps_its_pace() {
    let view = super::attachment::test_address_block();
    let att = super::attachment::register(
        view,
        view + 8,
        &super::attachment::AttachLatches {
            hwnd: 0x40,
            flags: super::attachment::AttachFlags::empty(),
            color_space: mtld3d_shared::mtl::ColorSpacePolicy::Passthrough,
            pacing_bits: 0,
            backing_scale: 1,
            backing_scale_sink: 0,
            cursor_kick_sink: 0,
            client_surface_request_sink: 0,
            screen_sizes_sink: 0,
            present_stats_sink: 0,
            client_surface: 0,
        },
    );
    let cap = 1.0 / 30.0;
    att.set_min_present_duration(cap);
    att.set_window_occluded(false);
    assert_eq!(pacing(Some(&att)), Some(Duration::from_secs_f64(cap)));
    att.set_window_occluded(true);
    assert_eq!(
        pacing(Some(&att)),
        Some(Duration::from_secs_f64(cap)),
        "an occluded window is paced too"
    );
    att.set_min_present_duration(0.0);
    assert_eq!(pacing(Some(&att)), None, "no duration, no pace");
    assert_eq!(pacing(None), None, "no attachment, no pace");
    super::attachment::unregister(view);
}

/// The presenter keeps the pace of an occluded window and of a visible one that displays nothing.
///
/// A visible window whose paced presents the display shows is paced by the
/// display alone; one whose last paced presents all came back undisplayed is
/// held on the presenter's clock as an occluded one is, until one is shown.
#[test]
fn the_presenter_paces_a_window_that_displays_nothing() {
    let view = super::attachment::test_address_block();
    let att = super::attachment::register(
        view,
        view + 8,
        &super::attachment::AttachLatches {
            hwnd: 0x41,
            flags: super::attachment::AttachFlags::empty(),
            color_space: mtld3d_shared::mtl::ColorSpacePolicy::Passthrough,
            pacing_bits: 0,
            backing_scale: 1,
            backing_scale_sink: 0,
            cursor_kick_sink: 0,
            client_surface_request_sink: 0,
            screen_sizes_sink: 0,
            present_stats_sink: 0,
            client_surface: 0,
        },
    );
    let cap = Duration::from_secs_f64(1.0 / 30.0);
    att.set_min_present_duration(cap.as_secs_f64());
    assert_eq!(
        own_clock_pace(&att),
        None,
        "a shown window is paced by the display"
    );
    att.set_window_occluded(true);
    assert_eq!(own_clock_pace(&att), Some(cap), "an occluded window");
    att.set_window_occluded(false);
    for _ in 0..super::attachment::UNDISPLAYED_PACED_LIMIT {
        att.note_paced_present(false);
    }
    assert_eq!(
        own_clock_pace(&att),
        Some(cap),
        "a visible window that displayed none of its last paced presents"
    );
    att.note_paced_present(true);
    assert_eq!(own_clock_pace(&att), None, "until one is displayed");
    super::attachment::unregister(view);
}

/// A hold lasts until its deadline, and a stop ends it early.
#[test]
fn a_hold_ends_at_its_deadline_or_at_a_stop() {
    let state = state_with(empty_inner());
    let start = Instant::now();
    assert!(hold_until(&state, start + PACING), "the deadline passes");
    assert!(start.elapsed() >= PACING, "the hold lasted its duration");

    let holder = {
        let state = Arc::clone(&state);
        thread::spawn(move || hold_until(&state, Instant::now() + Duration::from_secs(30)))
    };
    thread::sleep(Duration::from_millis(50));
    state.lock().flags.insert(PresenterFlags::STOP);
    state.presenter_cv.notify_all();
    assert!(!holder.join().unwrap(), "the stop ended the hold");
}

/// An idle wait releases a held present at once rather than sitting out its pace.
#[test]
fn an_idle_wait_releases_a_held_present() {
    let state = state_with(empty_inner());
    let holder = {
        let state = Arc::clone(&state);
        thread::spawn(move || hold_until(&state, Instant::now() + Duration::from_secs(30)))
    };
    thread::sleep(Duration::from_millis(50));
    state.lock().flags.insert(PresenterFlags::DRAIN);
    state.presenter_cv.notify_all();
    assert!(holder.join().unwrap(), "the drain released the present");
}

/// An occluded drop releases the presents at or below it and keeps the ones behind it owed.
///
/// The present committed while the window was shown is released, since the
/// display may not show it now. The packet behind the dropped one still has
/// to be held to the window's pace when the presenter reaches it, so its
/// mark keeps the frame-latency floor below it.
#[test]
fn an_occluded_drop_keeps_the_presents_behind_it_owed() {
    use super::super::submission::RetirementCounter;

    let floor = AtomicU64::new(0);
    let state = state_with(empty_inner());
    // SAFETY: `floor` outlives every use of the signal in this test.
    state
        .frame_signal()
        .attach(unsafe { RetirementCounter::from_address(core::ptr::from_ref(&floor) as u64) });
    // Committed and handed to its drawable's handler: held outside any packet.
    let committed = state.frame_signal().note_submission(3, Some(PACING));
    for seq in [4, 5] {
        let mut next = packet(seq, None);
        next.set_mark(state.frame_signal().note_submission(seq, Some(PACING)));
        state.lock().pending.push_back(next);
    }
    assert_eq!(floor.load(Ordering::Acquire), 2);
    drop_occluded(&state, 4);
    assert_eq!(
        floor.load(Ordering::Acquire),
        4,
        "the committed present and the dropped one are released, the next one is not"
    );
    drop_front(&state, 5);
    assert_eq!(floor.load(Ordering::Acquire), 5);
    drop(committed);
}
