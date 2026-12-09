//! Presentation of frames a present clock paces (`present.clock`).
//!
//! `Present` returns on a clock of its own at the rate of the device's
//! display mode, whatever the panel runs at, so nothing here paces the game:
//! each frame names the time it is shown ([`ClockSchedule`]), the display
//! shows what it has a refresh for, and the game's rendering never waits for
//! the display. Every choice of which frame is shown, when, and which are
//! dropped is the pacer's ([`PresentPacer`]); this module does what it
//! decides with Metal and Core Animation. Three things differ from the
//! module's default arrangement.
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
//!   free), then asks the pacer what to do ([`PresentPacer::next`]): present
//!   a frame at its time (`presentDrawable atTime:`), or wait, holding the
//!   drawable, for a time or a newer frame. The drawable's presented handler
//!   reports when the display showed the frame, with when the present's
//!   completed handler saw its GPU work end.
//!
//! Ring size: [`CLOCK_SLOTS`]. A copy takes, of the slots no waiting frame
//! reads, the one presented longest ago ([`free_slot`]), since its copy waits
//! for that present. A copy that finds every slot read by a frame still
//! waiting takes the oldest waiting frame's slot: that frame would have given
//! way to a newer one anyway.

use std::{
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use block2::RcBlock;
use mtld3d_core::present_pacing::{
    ClockSchedule, Dropped, Next, PresentPacer, WaitingFrames, Watch,
};
use mtld3d_shared::perf::{CommandBufferRole, NanosSetTimer};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBlitCommandEncoder, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLDevice, MTLEvent, MTLOrigin, MTLSize, MTLTexture,
};
use objc2_quartz_core::CAMetalLayer;

use super::{
    Inner, PresentPacket, PresentState, PresenterFlags, command, diagnostics, drop_packet,
    ensure_slot, pop_and_drop,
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

/// What a device presents clocked frames with.
///
/// The queue of its presents, the two events that order them against the
/// render queue, and the pacer that picks the frames the display shows.
pub struct ClockPresent {
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// Signaled by a frame's copy into its slot, with the frame's sequence.
    copied: Retained<ProtocolObject<dyn MTLEvent>>,
    /// Signaled by a present once it has read its slot, with its sequence.
    shown: Retained<ProtocolObject<dyn MTLEvent>>,
    /// The pacer; the presenter decides under its lock, and the handlers report under it.
    pacer: Arc<Mutex<PresentPacer>>,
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
            pacer: Arc::new(Mutex::new(PresentPacer::new())),
        })
    }

    /// The pacer, locked.
    fn pacer(&self) -> MutexGuard<'_, PresentPacer> {
        lock_pacer(&self.pacer)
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
/// A drawable, then the frame the pacer picks for it ([`PresentPacer::next`]),
/// presented at the time it names. `false` once the state is stopped.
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
    let refresh = attachment.as_deref().map_or(0, refresh_ns);
    let adaptive = attachment
        .as_deref()
        .is_some_and(attachment::Attachment::refresh_adaptive);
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
    let present = loop {
        let now_ns = host_clock::now_ns();
        let next = clock.pacer().next(
            &mut Waiting {
                inner: &mut inner,
                record,
            },
            now_ns,
            refresh,
            adaptive,
        );
        let events = clock.pacer().take_events();
        for event in events {
            eprintln!(
                "[pacer {}.{:03}] {event}",
                now_ns / 1_000_000_000,
                now_ns / 1_000_000 % 1000
            );
        }
        match next {
            Next::Present(present) => break present,
            Next::Idle => return true,
            Next::Wait { until_ns } => {
                // Until the time, a newer frame, or a stop: the drawable is
                // kept, so the frame the wait ends on commits at once.
                let newest = inner.pending.back().map(|packet| packet.seq);
                let timeout = Duration::from_nanos(until_ns.saturating_sub(now_ns));
                inner = state
                    .presenter_cv
                    .wait_timeout_while(inner, timeout, |inner| {
                        inner.pending.back().map(|packet| packet.seq) == newest
                            && !inner.flags.contains(PresenterFlags::STOP)
                    })
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                if inner.flags.contains(PresenterFlags::STOP) {
                    return true;
                }
            }
        }
    };
    let seq = present.seq;
    let schedule = present.schedule;
    let Some((index, source)) =
        inner
            .pending
            .front()
            .and_then(|front| front.slot)
            .and_then(|index| {
                inner.slots[index]
                    .as_ref()
                    .and_then(|slot| slot.texture.into_retained())
                    .map(|texture| (index, texture))
            })
    else {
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
    let ready = Arc::new(AtomicU64::new(0));
    let watch = clock.pacer().committed(&present, host_clock::now_ns());
    if let Some(watch) = watch {
        watch_shown(clock, &drawable, watch, Arc::clone(&ready));
    }
    #[cfg(native_host)]
    note_for_host_when_shown(record, &drawable, schedule);
    if let Some(slot) = inner.slots[index].as_mut() {
        slot.shown = seq;
    }
    super::super::upscale::retire_evicted(&cb, record.upscale());
    let present_ptr = state.present_retired_ptr();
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
            ready.store(
                super::super::layer::host_seconds_to_ns(cb.GPUEndTime()),
                Ordering::Release,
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
    let packet = inner.pending.pop_front();
    inner.committed_present_seq = inner.committed_present_seq.max(seq);
    inner.presented_seq = seq;
    inner.note_drawable_wait(drawable_wait_ns);
    drop(inner);
    state.submit_cv.notify_all();
    drop(packet);
    true
}

/// The presenter's waiting packets, as the pacer reads, retimes and drops them.
struct Waiting<'a, 'g> {
    inner: &'a mut MutexGuard<'g, Inner>,
    record: &'a DeviceRecord,
}

impl WaitingFrames for Waiting<'_, '_> {
    fn count(&self) -> usize {
        self.inner.pending.len()
    }

    fn frame(&self, index: usize) -> (u64, ClockSchedule) {
        let packet = &self.inner.pending[index];
        (packet.seq, packet.schedule)
    }

    fn retime(&mut self, index: usize, schedule: ClockSchedule) {
        self.inner.pending[index].schedule = schedule;
    }

    /// Drop the packet unpresented; one the presenter would have shown next wakes a waiting submit.
    fn drop_frame(&mut self, index: usize, why: Dropped) {
        let packet = self
            .inner
            .pending
            .remove(index)
            .expect("the pacer drops a frame that is waiting");
        if matches!(why, Dropped::Superseded) {
            mtld3d_shared::crumb!("clock:superseded", packet.seq);
        }
        #[cfg(native_host)]
        note_for_host(self.record, packet.schedule, 0.0);
        drop_packet(self.inner, packet);
        if matches!(why, Dropped::Superseded) {
            self.record.present().submit_cv.notify_all();
        }
    }
}

/// Lock `pacer`, through a poisoning: its state is plain numbers, valid after any panic.
fn lock_pacer(pacer: &Mutex<PresentPacer>) -> MutexGuard<'_, PresentPacer> {
    pacer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Record on `record`, for a host, what the display did with a clocked frame.
///
/// The records are `mtld3d_shared::host_shown`'s. `presented_s` is its
/// `presentedTime`, 0 when it was not shown. Only the host-table build
/// records: no other build has a host to take the records.
#[cfg(native_host)]
fn note_for_host(record: &DeviceRecord, schedule: ClockSchedule, presented_s: f64) {
    if schedule.clocked() {
        record.host_shown().note(mtld3d_shared::host_shown::Shown {
            tick_ns: schedule.tick,
            present_at_ns: schedule.at_ns,
            presented_s,
        });
    }
}

/// Record, for a host, when the display shows `drawable`'s clocked frame, or that it did not.
#[cfg(native_host)]
fn note_for_host_when_shown(
    record: &Arc<DeviceRecord>,
    drawable: &ProtocolObject<dyn objc2_quartz_core::CAMetalDrawable>,
    schedule: ClockSchedule,
) {
    use objc2_metal::MTLDrawable as _;
    if schedule.clocked() {
        let record = Arc::clone(record);
        let handler = RcBlock::new(
            move |drawable: core::ptr::NonNull<ProtocolObject<dyn objc2_metal::MTLDrawable>>| {
                // SAFETY: Metal invokes the block with the presented drawable;
                // the pointer is valid for the handler's duration.
                note_for_host(
                    &record,
                    schedule,
                    unsafe { drawable.as_ref() }.presentedTime(),
                );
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

/// Report to the pacer when the display showed `drawable` ([`PresentPacer::shown`]).
///
/// With when its present's GPU work ended, which the present's completed
/// handler stores in `ready` (0 until it has: its GPU work is not done).
fn watch_shown(
    clock: &ClockPresent,
    drawable: &ProtocolObject<dyn objc2_quartz_core::CAMetalDrawable>,
    watch: Watch,
    ready: Arc<AtomicU64>,
) {
    use objc2_metal::MTLDrawable as _;
    let pacer = Arc::clone(&clock.pacer);
    let handler = RcBlock::new(
        move |drawable: core::ptr::NonNull<ProtocolObject<dyn objc2_metal::MTLDrawable>>| {
            // SAFETY: Metal invokes the block with the presented drawable;
            // the pointer is valid for the handler's duration.
            let presented_s = unsafe { drawable.as_ref() }.presentedTime();
            // A drawable never shown reports 0, which the pacer reads as such.
            let shown_ns = if presented_s > 0.0 {
                super::super::layer::host_seconds_to_ns(presented_s)
            } else {
                0
            };
            lock_pacer(&pacer).shown(&watch, shown_ns, ready.load(Ordering::Acquire));
        },
    );
    // SAFETY: objc2 typed binding; Metal copies (retains) the block on
    // registration, so the local `handler` may drop when this returns.
    unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };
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
