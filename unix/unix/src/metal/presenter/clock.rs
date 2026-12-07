//! Presentation of frames a present clock paces (`present.clock`).
//!
//! `Present` returns on a clock of its own at the rate of the device's
//! display mode, whatever the panel runs at, so nothing here paces the game:
//! each frame names the time it is shown ([`ClockSchedule`]), the display
//! shows what it has a refresh for, and the game's rendering never waits for
//! the display. Four things differ from the module's default arrangement.
//!
//! * Presents commit to a queue of their own. A present waiting for its
//!   drawable then holds nothing on the render queue, where Metal would
//!   otherwise run the next frame's buffers only after it.
//! * Every present reads a copy. The render queue no longer orders a present's
//!   read of the back buffer before the next frame's writes, so each
//!   present-bearing frame's own command buffer ends with a copy of its back
//!   buffer into a slot of a ring, and the present reads the slot. Two events
//!   order the queues on the GPU: the copy signals `copied` with the frame's
//!   sequence and the present waits for it; the present signals `shown` with
//!   its sequence, and the next copy into the same slot waits for that.
//! * The presenter takes a drawable first (`nextDrawable` blocks until one is
//!   free), then a frame, and presents it at its time (`presentDrawable
//!   atTime:`), oldest first, an older frame giving way once a newer one is
//!   already due. Which refresh shows a frame then follows the clock, not how
//!   long the frame took, and the queue between the game and the display is
//!   never deeper than the drawable pool.
//! * On a display slower than the clock a frame is also dropped when no newer
//!   one is waiting, if the display has no refresh for it ([`surplus`]) or to
//!   empty a queue of presents that stays full ([`drains`]). A game held to
//!   the display's rate never has two frames waiting, so nothing else would
//!   ever drop one and the queue would stay full.
//!
//! A frame is shown a headroom after the tick its `Present` returned on,
//! room for its GPU work, which the device's [`HeadroomGovernor`] learns
//! from when its frames finish ([`ClockPresent::schedule`]).
//!
//! Ring size: [`CLOCK_SLOTS`]. A copy takes, of the slots no waiting frame
//! reads, the one presented longest ago ([`free_slot`]), since its copy waits
//! for that present. A copy that finds every slot read by a frame still
//! waiting takes the oldest waiting frame's slot: that frame would have given
//! way to a newer one anyway.

use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use block2::RcBlock;
use mtld3d_shared::{
    frame_metadata::{PresentSchedule, ScheduleFlags},
    perf::{CommandBufferRole, NanosSetTimer},
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLEvent, MTLOrigin, MTLSize, MTLTexture,
};
use objc2_quartz_core::CAMetalLayer;

use super::{
    Inner, PresentPacket, PresentState, PresenterFlags, command, diagnostics, drop_packet,
    ensure_slot,
    headroom::{Finished, HeadroomGovernor, cap_ns, headroom_for, shown_at},
    pop_and_drop,
};
use crate::{
    LOG_TARGET, host_clock,
    metal::{
        handle::{IntoRetained, IntoRetainedLayer},
        layer::ScreenPixels,
        macdrv::attachment,
        record::DeviceRecord,
    },
};

/// When a clocked frame is shown, its tick, and the period of the clock that named it.
///
/// `at_ns` and `tick` are on the host clock, `at_ns` handed to
/// `presentDrawable atTime:`; all 0 for a frame no present clock paces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClockSchedule {
    pub at_ns: u64,
    /// The tick its `Present` returned on, host-clock nanoseconds.
    pub tick: u64,
    pub period_ns: u64,
}

impl ClockSchedule {
    /// No present clock: the frame is presented as soon as it is finished.
    pub const NONE: Self = Self {
        at_ns: 0,
        tick: 0,
        period_ns: 0,
    };

    /// Whether a present clock paces the frame.
    #[must_use]
    pub const fn clocked(self) -> bool {
        self.at_ns != 0
    }
}

/// At most one frame is dropped to empty the display's queue in this long.
const DRAIN_INTERVAL_NS: u64 = 1_000_000_000;

/// Slots a present-bearing frame copies into under a present clock.
pub const CLOCK_SLOTS: usize = 4;
const _: () = assert!(
    CLOCK_SLOTS <= super::SNAPSHOT_SLOTS,
    "the slots are the snapshot ring's"
);

/// The slot a copy takes: of those no waiting frame reads, the one presented longest ago.
///
/// A copy into a slot waits on the GPU for the slot's last present, so the
/// slot whose present is oldest is the one likeliest not to hold the frame
/// back. The first free slot would, with at most one frame waiting, be the
/// slot of the frame two before, and every frame would wait for a present
/// only two frames old: on a display slower than the clock, presents commit
/// at the display's rate, and the game, held to that rate, never gets ahead
/// far enough for an older frame to give way again. A slot never presented
/// counts as the oldest; of equals, the lowest index. `None` when a waiting
/// frame reads every slot.
pub(super) fn free_slot(inner: &Inner) -> Option<usize> {
    (0..CLOCK_SLOTS)
        .filter(|&i| !inner.pending.iter().any(|p| p.slot == Some(i)))
        .min_by_key(|&i| inner.slots[i].as_ref().map_or(0, |slot| slot.shown))
}

/// The least time a present takes when it waits for a display slower than the clock.
///
/// Three quarters of a refresh; `None` on a display that shows every frame of
/// the clock (a clock period of at least that), or of an unknown rate.
pub(super) const fn slow_present_ns(period_ns: u64, refresh_ns: u64) -> Option<u64> {
    let slow = refresh_ns / 4 * 3;
    if period_ns < slow { Some(slow) } else { None }
}

/// Whether the display has no refresh for the frame due at `due_ns`.
///
/// The frames already presented have every refresh before `free_ns`
/// ([`next_free`]; 0: none was presented), and the frame is due more than a
/// quarter of a refresh before that. A time further ahead than any frame
/// claims belongs to a clock since begun again, and drops nothing.
pub(super) const fn surplus(due_ns: u64, free_ns: u64, refresh_ns: u64) -> bool {
    due_ns + refresh_ns / 4 < free_ns && free_ns - due_ns <= 2 * refresh_ns
}

/// The first refresh free once the frame due at `due_ns` takes the one at `free_ns`.
///
/// Counted on from the refresh, not from the frame, so a frame a little late
/// for its refresh does not cost the next one its own; one more than half a
/// refresh late (or the first) starts the count again.
pub(super) const fn next_free(due_ns: u64, free_ns: u64, refresh_ns: u64) -> u64 {
    if due_ns > free_ns + refresh_ns / 2 || free_ns > due_ns + 2 * refresh_ns {
        due_ns + refresh_ns
    } else {
        free_ns + refresh_ns
    }
}

/// What the choice to drop a frame to empty the display's queue goes by, in nanoseconds.
pub(super) struct Drain {
    pub now: u64,
    pub due: u64,
    /// How long the last present to finish took, from its commit.
    pub last_present: u64,
    /// When a frame was last dropped for it (0: never).
    pub dropped_at: u64,
}

/// Whether the frame is dropped so that the display's queue of presents empties by one.
///
/// Presents take about a refresh to finish only while one ahead of them waits
/// for the display, and the frame is then late by more than half a clock
/// period. A lone frame that is merely late, or a game drawing at the
/// display's rate on time, does not count.
pub(super) const fn drains(drain: &Drain, period_ns: u64, slow_ns: u64) -> bool {
    drain.last_present >= slow_ns
        && drain.now > drain.due.saturating_add(period_ns / 2)
        && (drain.dropped_at == 0
            || drain.now.saturating_sub(drain.dropped_at) >= DRAIN_INTERVAL_NS)
}

/// What a device presents clocked frames with.
///
/// The queue of its presents, the two events that order them against the
/// render queue, and what the choice of frames a slower display shows keeps.
pub struct ClockPresent {
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// Signalled by a frame's copy into its slot, with the frame's sequence.
    copied: Retained<ProtocolObject<dyn MTLEvent>>,
    /// Signalled by a present once it has read its slot, with its sequence.
    shown: Retained<ProtocolObject<dyn MTLEvent>>,
    /// The first refresh no frame presented has taken ([`next_free`]; 0: none was presented).
    free_ns: AtomicU64,
    /// How long the last present to finish took, from its commit.
    last_present_ns: Arc<AtomicU64>,
    /// When a frame was last dropped to empty the display's queue (0: never).
    last_drain_ns: AtomicU64,
    /// The headroom learned from when frames finish, fed by their completion handlers.
    governor: Arc<Mutex<HeadroomGovernor>>,
    /// TRACE (test builds only): every finished clocked frame, one CSV line each,
    /// to the file `MTLD3D_CLOCK_TRACE` names with the process id appended.
    trace: Option<Arc<Mutex<ClockTrace>>>,
}

/// TRACE: the CSV writer behind `MTLD3D_CLOCK_TRACE`.
struct ClockTrace {
    out: std::io::BufWriter<std::fs::File>,
    lines: u32,
}

impl ClockTrace {
    fn open() -> Option<Arc<Mutex<Self>>> {
        use std::io::Write as _;
        let base = std::env::var_os("MTLD3D_CLOCK_TRACE")?;
        let mut path = std::path::PathBuf::from(base);
        path.as_mut_os_string().push(format!(".{}.csv", std::process::id()));
        let file = std::fs::File::create(&path).ok()?;
        let mut out = std::io::BufWriter::new(file);
        writeln!(
            out,
            "tick_ns,presented_ns,at_ns,gpu_start_ns,finish_ns,period_ns,cap_ns,queue_frames,stalled,restart"
        )
        .ok()?;
        log::info!(target: LOG_TARGET, "presenter: clock trace to {}", path.display());
        Some(Arc::new(Mutex::new(Self { out, lines: 0 })))
    }

    fn record(&mut self, fields: [u64; 10]) {
        use std::io::Write as _;
        let [a, b, c, d, e, f, g, h, i, j] = fields;
        let _ = writeln!(self.out, "{a},{b},{c},{d},{e},{f},{g},{h},{i},{j}");
        self.lines += 1;
        if self.lines % 120 == 0 {
            let _ = self.out.flush();
        }
    }
}

// SAFETY: Apple documents command queues as thread-safe (any thread creates
// command buffers on one) and events as objects command buffers on any queue
// encode waits and signals for. `commandBuffer` on the queue and encoding the
// events into a buffer are the only uses, from the submit and presenter
// threads; nothing here touches another surface of either.
unsafe impl Send for ClockPresent {}
// SAFETY: as above.
unsafe impl Sync for ClockPresent {}

impl ClockPresent {
    /// The present queue and events of a device on `device`.
    ///
    /// `None` when Metal gives none of them (logged once); the device's
    /// clocked frames then present as unclocked ones do.
    pub fn new(device: &ProtocolObject<dyn MTLDevice>) -> Option<Self> {
        let (Some(queue), Some(copied), Some(shown)) = (
            device.newCommandQueue(),
            device.newEvent(),
            device.newEvent(),
        ) else {
            mtld3d_shared::log_once_warn!(
                target: LOG_TARGET,
                "presenter: a present clock needs a queue and two events Metal did not give; \
                 this device presents its frames as soon as they are finished",
            );
            return None;
        };
        queue.setLabel(Some(&objc2_foundation::NSString::from_str(
            "mtld3d-present-queue",
        )));
        copied.setLabel(Some(&objc2_foundation::NSString::from_str(
            "mtld3d-present-copied",
        )));
        shown.setLabel(Some(&objc2_foundation::NSString::from_str(
            "mtld3d-present-shown",
        )));
        log::info!(
            target: LOG_TARGET,
            "presenter: frames on a present clock present on their own queue, each reading a \
             copy of its frame at the time the clock names",
        );
        Some(Self {
            queue,
            copied,
            shown,
            free_ns: AtomicU64::new(0),
            last_present_ns: Arc::new(AtomicU64::new(0)),
            last_drain_ns: AtomicU64::new(0),
            governor: Arc::new(Mutex::new(HeadroomGovernor::new())),
            trace: ClockTrace::open(),
        })
    }

    /// When the frame `cmd_buf` ends is shown, under the clock `wire` describes.
    ///
    /// The governor's headroom after the tick its `Present` returned on
    /// ([`shown_at`], [`headroom_for`]); the governor then learns from when
    /// `cmd_buf` finishes.
    pub fn schedule(
        &self,
        cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
        wire: PresentSchedule,
    ) -> ClockSchedule {
        let cap = cap_ns(wire.period_ns, wire.queue_frames);
        let headroom = headroom_for(
            &mut self.governor.lock().unwrap_or_else(PoisonError::into_inner),
            &wire,
            host_clock::now_ns(),
        );
        let at_ns = shown_at(&wire, headroom);
        self.learn_from(cmd_buf, wire, at_ns, cap);
        ClockSchedule {
            at_ns,
            tick: wire.tick_ns,
            period_ns: wire.period_ns,
        }
    }

    /// Have the governor learn when the frame `cmd_buf` ends finishes on the GPU.
    fn learn_from(
        &self,
        cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
        wire: PresentSchedule,
        at_ns: u64,
        cap: u64,
    ) {
        let governor = Arc::clone(&self.governor);
        let trace = self.trace.clone();
        let handler = RcBlock::new(
            move |cb_ptr: core::ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // SAFETY: Metal invokes the block with the buffer it ended; the
                // pointer is valid for the handler's duration.
                let cb = unsafe { cb_ptr.as_ref() };
                // A buffer released uncommitted, or one that failed, says
                // nothing of how long a frame takes.
                if !command::ended(cb) || cb.status() == MTLCommandBufferStatus::Error {
                    return;
                }
                // The GPU's end, on the host clock in seconds; the handler's
                // own time when Metal gives none.
                let end = cb.GPUEndTime();
                let finish_ns = if end > 0.0 {
                    Duration::try_from_secs_f64(end)
                        .ok()
                        .and_then(|end| u64::try_from(end.as_nanos()).ok())
                        .unwrap_or_else(host_clock::now_ns)
                } else {
                    host_clock::now_ns()
                };
                if let Some(trace) = &trace {
                    let start = cb.GPUStartTime();
                    let start_ns = if start > 0.0 {
                        Duration::try_from_secs_f64(start)
                            .ok()
                            .and_then(|start| u64::try_from(start.as_nanos()).ok())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    trace.lock().unwrap_or_else(PoisonError::into_inner).record([
                        wire.tick_ns,
                        wire.presented_ns,
                        at_ns,
                        start_ns,
                        finish_ns,
                        wire.period_ns,
                        cap,
                        u64::from(wire.queue_frames),
                        u64::from(wire.flags.contains(ScheduleFlags::STALLED)),
                        u64::from(wire.flags.contains(ScheduleFlags::RESTART)),
                    ]);
                }
                let mut governor = governor.lock().unwrap_or_else(PoisonError::into_inner);
                let raise = governor.observe(&Finished {
                    tick_ns: wire.tick_ns,
                    presented_ns: wire.presented_ns,
                    at_ns,
                    finish_ns,
                    cap_ns: cap,
                    queue_frames: wire.queue_frames,
                    stalled: wire.flags.contains(ScheduleFlags::STALLED),
                });
                let drift = governor.drift_report(finish_ns);
                drop(governor);
                if let Some(raise) = raise {
                    log::info!(
                        target: LOG_TARGET,
                        "presenter: present-clock headroom raised {} → {} ns: {} runs of late frames \
                         among the last {} counted; the third-slowest of the last two seconds \
                         finished {} ns after its tick",
                        raise.from_ns,
                        raise.to_ns,
                        raise.late,
                        raise.window,
                        raise.slowest_ns,
                    );
                }
                if let Some(drift) = drift {
                    log::info!(
                        target: LOG_TARGET,
                        "presenter: present-clock headroom drifting down: {} ns, need {} ns",
                        drift.headroom_ns,
                        drift.needed_ns,
                    );
                }
            },
        );
        // SAFETY: objc2 typed binding; Metal retains the block on registration,
        // so the local `handler` may drop when this returns.
        unsafe { cmd_buf.addCompletedHandler(RcBlock::as_ptr(&handler)) };
    }

    /// Have `cmd_buf` wait until the last present that read `slot` has read it.
    pub(super) fn encode_wait_for_slot(
        &self,
        cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
        slot: &super::Slot,
    ) {
        if slot.shown > 0 {
            cmd_buf.encodeWaitForEvent_value(&self.shown, slot.shown);
        }
    }
}

/// End a present-bearing frame with the copy its present reads.
///
/// Encodes into `cmd_buf`, the frame's own command buffer, after its work:
/// a wait for the slot's last present to have read it, the copy of the
/// packet's back buffer into the slot, and the signal its present waits for.
/// The packet reads the slot from then on. `false` when no copy could be
/// encoded (logged once); the presenter then drops the frame, since nothing
/// orders its read of the back buffer against the next frame.
pub fn copy_for_present(
    state: &PresentState,
    clock: &ClockPresent,
    cmd_buf: &ProtocolObject<dyn MTLCommandBuffer>,
    packet: &mut PresentPacket,
) -> bool {
    let Some(source) = packet.source.into_retained() else {
        return false;
    };
    let mut inner = state.lock();
    let index = loop {
        if let Some(free) = free_slot(&inner) {
            break free;
        }
        // Every slot is read by a frame still waiting: the oldest gives way.
        let Some(oldest) = inner.pending.pop_front() else {
            return false;
        };
        mtld3d_shared::crumb!("clock:giveway", oldest.seq);
        drop_packet(&mut inner, oldest);
    };
    let device = cmd_buf.device();
    let Some(slot_texture) = ensure_slot(&mut inner, index, &source, &device) else {
        return false;
    };
    if let Some(slot) = inner.slots[index].as_ref() {
        clock.encode_wait_for_slot(cmd_buf, slot);
    }
    let Some(blit) = cmd_buf.blitCommandEncoder() else {
        mtld3d_shared::log_once_warn!(
            target: LOG_TARGET,
            "presenter: blitCommandEncoder() returned nil for a frame's copy; the frame is not \
             presented",
        );
        return false;
    };
    blit.setLabel(Some(&objc2_foundation::NSString::from_str(
        "mtld3d-present-copy",
    )));
    let origin = MTLOrigin { x: 0, y: 0, z: 0 };
    let size = MTLSize {
        width: source.width(),
        height: source.height(),
        depth: 1,
    };
    // SAFETY: objc2 typed binding; both textures are live, same format and
    // extent (`ensure_slot`), and the region is their whole level 0.
    unsafe {
        blit.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toTexture_destinationSlice_destinationLevel_destinationOrigin(
            &source, 0, 0, origin, size, &slot_texture, 0, 0, origin,
        );
    }
    blit.endEncoding();
    cmd_buf.encodeSignalEvent_value(&clock.copied, packet.seq);
    if let Some(slot) = inner.slots[index].as_mut() {
        slot.reader = packet.seq;
    }
    drop(inner);
    packet.slot = Some(index);
    mtld3d_shared::crumb!("clock:copy", packet.seq, index as u64);
    true
}

/// One presenter iteration for clocked frames.
///
/// A drawable, then the frame it shows: the oldest waiting one, at the time
/// its clock named. `false` once the state is stopped.
pub fn present_frame(record: &Arc<DeviceRecord>, clock: &ClockPresent) -> bool {
    let state = record.present();
    let (layer, view, source_size) = {
        let inner = state.lock();
        let mut inner = state
            .presenter_cv
            .wait_while(inner, |inner| {
                inner.pending.is_empty() && !inner.flags.contains(PresenterFlags::STOP)
            })
            .unwrap_or_else(PoisonError::into_inner);
        if inner.flags.contains(PresenterFlags::STOP) {
            while let Some(packet) = inner.pending.pop_front() {
                drop_packet(&mut inner, packet);
            }
            state.submit_cv.notify_all();
            return false;
        }
        let newest = inner.pending.back().expect("the wait ended on a packet");
        let picked = (newest.layer, newest.view, newest.source_size);
        drop(inner);
        picked
    };
    let attachment = attachment::find(view);
    // An occluded window shows nothing, and its compositor recycles no
    // drawables: every frame waiting is dropped, as `nextDrawable` would only
    // run out its timeout. The clock, not the display, paces the game, so
    // nothing has to be held to a duration here.
    if attachment.as_ref().is_some_and(|att| att.window_occluded()) && !state.present_occluded {
        drop_all(state);
        return true;
    }
    let Some(layer): Option<Retained<CAMetalLayer>> = IntoRetainedLayer::into_retained(layer)
    else {
        drop_all(state);
        return true;
    };
    let screen = attachment
        .as_deref()
        .map_or(ScreenPixels::UNKNOWN, attachment::Attachment::screen_pixels);
    let _ = super::super::layer::sync_drawable_size(&layer, &screen, Some(source_size));
    let mut drawable_wait_ns: u64 = 0;
    let drawable = {
        let _wait = NanosSetTimer::start(&raw mut drawable_wait_ns);
        layer.nextDrawable()
    };
    state.note_stall(drawable.is_none());
    let Some(drawable) = drawable else {
        drop_all(state);
        return true;
    };

    let mut inner = state.lock();
    // Frames are presented at their times, in order: an older one gives way
    // only once a newer frame is already due, as it could no longer be shown
    // at its own time. A frame no clock timed (one queued before a `Reset`
    // took the device to the clock) gives way to any newer one.
    let now_ns = host_clock::now_ns();
    while inner.pending.len() > 1 {
        let next_due = inner.pending.get(1).map_or(0, |next| next.schedule.at_ns);
        let scheduled = inner
            .pending
            .front()
            .is_some_and(|front| front.schedule.clocked());
        if scheduled && next_due > now_ns {
            break;
        }
        let older = inner.pending.pop_front().expect("more than one is waiting");
        #[cfg(native_host)]
        note_for_host(older.schedule, 0.0);
        drop_packet(&mut inner, older);
    }
    let Some(front) = inner.pending.front() else {
        return true;
    };
    let seq = front.seq;
    let schedule = front.schedule;
    if schedule.clocked() && unshowable(clock, schedule, now_ns, attachment.as_deref()) {
        mtld3d_shared::crumb!("clock:surplus", seq);
        #[cfg(native_host)]
        note_for_host(schedule, 0.0);
        pop_and_drop(&mut inner, state);
        return true;
    }
    let Some((index, source)) = front.slot.and_then(|index| {
        inner.slots[index]
            .as_ref()
            .and_then(|slot| slot.texture.into_retained())
            .map(|texture| (index, texture))
    }) else {
        // No copy was made: nothing orders a read of the back buffer.
        pop_and_drop(&mut inner, state);
        return true;
    };
    let Some(cb) = diagnostics::command_buffer(&clock.queue) else {
        mtld3d_shared::log_once_warn!(
            target: LOG_TARGET,
            "presenter: commandBuffer() returned nil on the present queue; the frame is not \
             presented",
        );
        pop_and_drop(&mut inner, state);
        return true;
    };
    cb.setLabel(Some(&objc2_foundation::NSString::from_str(&format!(
        "mtld3d-present-{seq:#x}"
    ))));
    cb.encodeWaitForEvent_value(&clock.copied, seq);
    command::encode_present(
        &cb,
        &drawable,
        &command::PresentEncode {
            record,
            attachment: attachment.as_ref(),
            source: &source,
            seq,
            drawable_wait_ns,
            present_at_ns: schedule.at_ns,
        },
    );
    cb.encodeSignalEvent_value(&clock.shown, seq);
    #[cfg(native_host)]
    note_for_host_when_shown(&drawable, schedule);
    if let Some(slot) = inner.slots[index].as_mut() {
        slot.shown = seq;
    }
    let refresh = attachment.as_deref().map_or(0, refresh_ns);
    super::super::upscale::retire_evicted(&cb, record.upscale());
    let present_ptr = state.present_retired_ptr();
    let committed_ns = host_clock::now_ns();
    let last_present_ns = Arc::clone(&clock.last_present_ns);
    let owner = Arc::clone(record);
    let handler = RcBlock::new(
        move |cb_ptr: core::ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
            // SAFETY: Metal invokes the block with the buffer it ended; the
            // pointer is valid for the handler's duration.
            let cb = unsafe { cb_ptr.as_ref() };
            // A buffer released uncommitted runs its handlers too, and never
            // ran: nothing to record or publish.
            if !command::ended(cb) {
                return;
            }
            last_present_ns.store(
                host_clock::now_ns().saturating_sub(committed_ns),
                Ordering::Relaxed,
            );
            owner.gpu_time().record(CommandBufferRole::Present, cb);
            if cb.status() == MTLCommandBufferStatus::Error {
                let (code, desc) = command::command_buffer_error(cb.error().as_deref());
                mtld3d_shared::log_once_warn_by!(
                    target: LOG_TARGET,
                    key: code,
                    "presenter: present buffer for frame seq={seq} failed on the GPU (code \
                     {code}: {desc}); the drawable showed undefined memory",
                );
            }
            command::retire_finished(owner.pending(), present_ptr, 0, "present-retire");
        },
    );
    // SAFETY: objc2 typed binding; Metal retains the block on registration,
    // so the local `handler` may drop when this returns.
    unsafe { cb.addCompletedHandler(RcBlock::as_ptr(&handler)) };
    mtld3d_shared::crumb!("present:commit", seq);
    command::commit_registered(record.pending(), &cb, present_ptr, seq);
    let free_ns = clock.free_ns.load(Ordering::Relaxed);
    clock.free_ns.store(
        next_free(schedule.at_ns, free_ns, refresh),
        Ordering::Relaxed,
    );
    let packet = inner.pending.pop_front();
    inner.committed_present_seq = inner.committed_present_seq.max(seq);
    inner.presented_seq = seq;
    inner.note_drawable_wait(drawable_wait_ns);
    drop(inner);
    state.submit_cv.notify_all();
    drop(packet);
    true
}

/// Record, for a host, what the display did with a clocked frame (`mtld3d_shared::host_shown`).
///
/// `presented_s` is its `presentedTime`, 0 when it was not shown. Only the
/// host-table build records: no other build has a host to take the records.
#[cfg(native_host)]
fn note_for_host(schedule: ClockSchedule, presented_s: f64) {
    if schedule.clocked() {
        mtld3d_shared::host_shown::note(mtld3d_shared::host_shown::Shown {
            tick_ns: schedule.tick,
            present_at_ns: schedule.at_ns,
            presented_s,
        });
    }
}

/// Record, for a host, when the display shows `drawable`'s clocked frame, or that it did not.
#[cfg(native_host)]
fn note_for_host_when_shown(
    drawable: &ProtocolObject<dyn objc2_quartz_core::CAMetalDrawable>,
    schedule: ClockSchedule,
) {
    use objc2_metal::MTLDrawable as _;
    if schedule.clocked() {
        let handler = RcBlock::new(
            move |drawable: core::ptr::NonNull<ProtocolObject<dyn objc2_metal::MTLDrawable>>| {
                // SAFETY: Metal invokes the block with the presented drawable;
                // the pointer is valid for the handler's duration.
                note_for_host(schedule, unsafe { drawable.as_ref() }.presentedTime());
            },
        );
        // SAFETY: objc2 typed binding; Metal copies (retains) the block on
        // registration, so the local `handler` may drop when this returns.
        unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };
    }
}

/// The display's refresh period under the window, in nanoseconds (0: unknown).
fn refresh_ns(attachment: &attachment::Attachment) -> u64 {
    Duration::try_from_secs_f64(attachment.refresh_period_sec())
        .ok()
        .and_then(|period| u64::try_from(period.as_nanos()).ok())
        .unwrap_or(0)
}

/// Whether a clocked frame is dropped though no newer one is waiting.
///
/// Only on a display slower than the clock ([`slow_present_ns`]): by
/// [`surplus`] or by [`drains`], which it records.
fn unshowable(
    clock: &ClockPresent,
    schedule: ClockSchedule,
    now_ns: u64,
    attachment: Option<&attachment::Attachment>,
) -> bool {
    let refresh_ns = attachment.map_or(0, refresh_ns);
    let Some(slow_ns) = slow_present_ns(schedule.period_ns, refresh_ns) else {
        return false;
    };
    if surplus(
        schedule.at_ns,
        clock.free_ns.load(Ordering::Relaxed),
        refresh_ns,
    ) {
        return true;
    }
    let drain = Drain {
        now: now_ns,
        due: schedule.at_ns,
        last_present: clock.last_present_ns.load(Ordering::Relaxed),
        dropped_at: clock.last_drain_ns.load(Ordering::Relaxed),
    };
    if !drains(&drain, schedule.period_ns, slow_ns) {
        return false;
    }
    clock.last_drain_ns.store(now_ns, Ordering::Relaxed);
    true
}

/// Drop every frame waiting: its window shows nothing, or no drawable came.
fn drop_all(state: &PresentState) {
    {
        let mut inner = state.lock();
        while let Some(packet) = inner.pending.pop_front() {
            drop_packet(&mut inner, packet);
        }
    }
    state.submit_cv.notify_all();
}
