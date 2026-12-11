//! The present clock's frame ring and show thread.
//!
//! A window under a present clock (`present.clock`) has each frame's present
//! pass written into a texture of its ring rather than into a drawable, so
//! the presenter never waits in `nextDrawable` for a clocked frame: it hands
//! the frame to the show thread and holds it to its tick, where its `Present`
//! returns. The presenter makes no `CAMetalLayer` setter call for a clocked
//! frame either. The show thread sizes the frame's own layer's drawable to
//! the frame's slot, acquires a drawable on it, copies the ring texture onto
//! it and presents it at the time the window's pacer names, on the queue the
//! pass was committed on, so the queue orders the copy after the pass.
//!
//! The ring is this device's on the window, kept on its attachment record
//! ([`crate::metal::macdrv::attachment::clock_ring`]), so every pass into it
//! and every copy out of it is committed on this device's queue. A slot is
//! queued from the presenter's claim until the show thread takes the frame,
//! and showing until the copy out of it is committed. The presenter never
//! waits for a slot: when none is free, the window's oldest frame not yet
//! taken gives way. That is the one place a frame is dropped for being
//! behind; the show thread shows every frame it takes, however late.
//!
//! Each window this device presents into on the clock has a pacer
//! ([`pacing`]), kept for as long as the device's ring on it. Asked about the
//! oldest frame, with the window's frames behind it, it says when to show it,
//! to drop it, or to ask again later, and it is told when the display showed
//! each frame it timed. It follows the display's refresh grid from those
//! times, so frames are shown at one latency and a backlog the display
//! leaves is drained.
//!
//! Lock order: this state's `inner`, then a window's rings; the presenter's
//! `inner` is above both. This device's ring changes only under this
//! state's `inner`, so a wait on its condition variable sees every change.
//! None is held across `setDrawableSize:`, `nextDrawable`, a texture's
//! creation or a GPU wait.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use block2::RcBlock;
use mtld3d_shared::{
    mtl_handle::{CAMetalLayerKind, MTLCommandQueueKind, MetalHandle},
    perf::NanosSetTimer,
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLDrawable, MTLPixelFormat, MTLTexture,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::{
    LOG_TARGET,
    metal::{
        command::{self, diagnostics},
        handle::{IntoRetained, IntoRetainedLayer, ReleaseRetain},
        layer::{
            PresentClock, apply_drawable_size, host_clock_now, host_seconds_at, host_seconds_to_ns,
        },
        letterbox::PresentTarget,
        macdrv::attachment::{
            Attachment,
            clock_ring::{CLOCK_SLOTS, ClockRing, SlotTexture, SlotUse},
        },
        record::DeviceRecord,
    },
    scheduling::ThreadClass,
};

mod pacing;

use pacing::{
    thinned::Move,
    window::{Display, Pacing, Waiting, WindowPacer},
};

/// A claimed ring slot and its texture, retained for the pass that writes it.
pub type ClaimedSlot = (usize, Retained<ProtocolObject<dyn MTLTexture>>);

/// Rings taken off their windows, each with its window, to be dropped with no lock held.
type TakenRings = Vec<(Arc<Attachment>, Option<ClockRing>)>;

/// The show thread's state, one per presenter.
pub struct ClockState {
    inner: Mutex<ClockInner>,
    /// Woken when a frame is queued, a slot frees, a copy completes, or the state stops.
    changed: Condvar,
    /// The show thread, started with the first clocked frame.
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Whether the show thread's last drawable acquisition failed, for the stall dump.
    ///
    /// The show thread's own edge, apart from the presenter's, so a device
    /// with a clocked and a direct window does not clear the edge the other
    /// thread set and swallow its dump.
    stalled: AtomicBool,
    /// Whether this device may have a ring on a window, so a present off the clock skips the lock.
    ///
    /// Set by a claim, cleared when a leave takes the device's last ring.
    /// Both run on the presenter thread, which alone reads it ([`settle`]).
    has_rings: AtomicBool,
}

/// A frame released on the clock, from the presenter's claim to the show thread's copy.
///
/// Carries its own attachment and a retain on its own layer, so the copy
/// lands in the drawable of the window the frame was rendered for.
pub struct ClockFrame {
    seq: u64,
    att: Arc<Attachment>,
    layer: MetalHandle<CAMetalLayerKind>,
    slot: usize,
    tick: Instant,
    /// `tick` on the host clock, read once so every call to the pacer names the frame alike.
    tick_ns: u64,
    clock: PresentClock,
    /// The width and height of the frame's source, for the drawable's log line.
    source: (usize, usize),
}

struct ClockInner {
    /// Frames for the show thread, oldest first.
    queue: VecDeque<ClockFrame>,
    /// Slots of every ring that are showing.
    showing: usize,
    /// Copies committed whose command buffer has not completed, for the idle wait.
    copies: usize,
    /// The windows this device has a ring on, so a stop takes the rings away, each with its pacer.
    windows: Vec<PacedWindow>,
    stop: bool,
}

/// A window this device has a ring on, and the pacer of the device's frames in it.
struct PacedWindow {
    att: Weak<Attachment>,
    pacer: WindowPacer,
}

impl ClockState {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(ClockInner {
                queue: VecDeque::new(),
                showing: 0,
                copies: 0,
                windows: Vec::new(),
                stop: false,
            }),
            changed: Condvar::new(),
            thread: Mutex::new(None),
            stalled: AtomicBool::new(false),
            has_rings: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ClockInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tell the pacer of `att`'s frames when its frame `seq` reached the screen.
    ///
    /// Its copy completed on the GPU at `ready_ns` and it was shown at `shown_ns` (0: never).
    /// Nothing when the device's ring on the window is gone, and its pacer with it.
    ///
    /// When the frame shows the rate rule keeping a tick earlier than the
    /// display needs, or one about to miss its refresh, its bookings move a
    /// clock period (`pacing::thinned`), after the device's lock is let go.
    fn report(&self, att: *const Attachment, seq: u64, shown_ns: u64, ready_ns: u64) {
        let mut inner = self.lock();
        let Some(window) = inner
            .windows
            .iter_mut()
            .find(|window| window.att.as_ptr() == att)
        else {
            return;
        };
        let later = window.pacer.report(seq, shown_ns, ready_ns);
        let owner = window.att.upgrade();
        drop(inner);
        match (later, owner) {
            (Some(Move::Later(period)), Some(owner)) => {
                owner.shift_refresh(Duration::from_nanos(period), true);
            }
            (Some(Move::Earlier(period)), Some(owner)) => {
                owner.shift_refresh(Duration::from_nanos(period), false);
            }
            _ => {}
        }
    }

    /// Count a copy's command buffer completed and wake the idle wait.
    fn copy_completed(&self) {
        let mut inner = self.lock();
        inner.copies = inner.copies.saturating_sub(1);
        drop(inner);
        self.changed.notify_all();
    }
}

impl Default for ClockState {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockFrame {
    /// Take ownership of one retain on `layer` for the frame's lifetime.
    pub fn new(
        seq: u64,
        att: Arc<Attachment>,
        layer: Retained<CAMetalLayer>,
        slot: usize,
        tick: Instant,
        clock: PresentClock,
        source: (usize, usize),
    ) -> Self {
        // SAFETY: `Retained::into_raw` transfers the retain into the raw
        // address; the handle carries it until `Drop` releases it.
        let layer =
            unsafe { MetalHandle::<CAMetalLayerKind>::new(Retained::into_raw(layer) as u64) };
        let (now, host_now) = host_clock_now();
        Self {
            seq,
            att,
            layer,
            slot,
            tick,
            tick_ns: host_seconds_to_ns(host_seconds_at(tick, now, host_now)),
            clock,
            source,
        }
    }
}

impl Drop for ClockFrame {
    fn drop(&mut self) {
        // SAFETY: the handle holds the retain `new` took and no copy of it
        // outlives the frame; a command buffer that presented into the layer
        // holds its own.
        unsafe { self.layer.release_retain() };
    }
}

impl ClockInner {
    /// The key of this device's rings on its windows: this state's address.
    ///
    /// Fixed while the device lives: the state lives in its device record,
    /// and the rings go when the presenter stops ([`stop_and_join`]).
    fn key(&self) -> usize {
        core::ptr::from_ref(self).addr()
    }

    /// Mark `att`'s slot `slot` free, and count a showing slot out.
    fn free(&mut self, att: &Attachment, slot: usize) {
        let key = self.key();
        if att.clock_rings().ring(key).set_use(slot, SlotUse::Free) == SlotUse::Showing {
            self.showing = self.showing.saturating_sub(1);
        }
    }

    /// Take the frames of `att`, or of every window for `None`, out of the queue; free their slots.
    fn drop_queued(&mut self, att: Option<&Arc<Attachment>>) -> Vec<ClockFrame> {
        let (dropped, kept): (Vec<ClockFrame>, Vec<ClockFrame>) = self
            .queue
            .drain(..)
            .partition(|frame| att.is_none_or(|att| Arc::ptr_eq(&frame.att, att)));
        self.queue = kept.into();
        for frame in &dropped {
            self.free(&frame.att, frame.slot);
        }
        dropped
    }

    /// Whether a slot of this device's ring on `att`, or of any ring for `None`, is showing.
    fn showing(&self, att: Option<&Arc<Attachment>>) -> bool {
        att.map_or(self.showing > 0, |att| {
            att.clock_rings()
                .get(self.key())
                .is_some_and(ClockRing::any_showing)
        })
    }

    /// Mark a slot of this device's ring on `att` queued: a free one, else the oldest frame's.
    ///
    /// The window's oldest frame the show thread has not taken gives way and
    /// is returned, to be traced as overtaken. `drop-full` when every slot is
    /// showing. See [`claim`].
    fn claim_slot(
        &mut self,
        att: &Arc<Attachment>,
    ) -> Result<(usize, Option<ClockFrame>), &'static str> {
        let key = self.key();
        let mut rings = att.clock_rings();
        let ring = rings.ring(key);
        let (index, overtaken) = if let Some(index) = ring.free_slot() {
            (index, None)
        } else {
            let oldest = self
                .queue
                .iter()
                .position(|frame| Arc::ptr_eq(&frame.att, att));
            let overtaken = oldest
                .and_then(|position| self.queue.remove(position))
                .ok_or("drop-full")?;
            (overtaken.slot, Some(overtaken))
        };
        ring.set_use(index, SlotUse::Queued);
        drop(rings);
        self.note_window(att);
        Ok((index, overtaken))
    }

    /// Note that this device has a ring on `att`, for [`Self::take_rings`].
    fn note_window(&mut self, att: &Arc<Attachment>) {
        if !self
            .windows
            .iter()
            .any(|window| window.att.as_ptr() == Arc::as_ptr(att))
        {
            self.windows.retain(|window| window.att.strong_count() > 0);
            self.windows.push(PacedWindow {
                att: Arc::downgrade(att),
                pacer: WindowPacer::new(),
            });
        }
    }

    /// `att`'s queued frames, oldest first, as its pacer reads them, and how many.
    ///
    /// Another window's frames are not among them.
    fn waiting_of(&self, att: &Arc<Attachment>) -> ([Waiting; CLOCK_SLOTS], usize) {
        let mut waiting = [Waiting::NONE; CLOCK_SLOTS];
        let mut count = 0;
        for (slot, frame) in waiting.iter_mut().zip(
            self.queue
                .iter()
                .filter(|frame| Arc::ptr_eq(&frame.att, att)),
        ) {
            *slot = Waiting {
                seq: frame.seq,
                tick_ns: frame.tick_ns,
                period_ns: frame.clock.period_ns(),
                thinned: frame.clock.outrun_refresh().is_some(),
            };
            count += 1;
        }
        (waiting, count)
    }

    /// The `seq` of the oldest and the newest frame queued.
    fn ends(&self) -> (Option<u64>, Option<u64>) {
        (
            self.queue.front().map(|frame| frame.seq),
            self.queue.back().map(|frame| frame.seq),
        )
    }

    /// What each window's pacer says of its oldest frame at `now_ns`; `None` with no frame queued.
    ///
    /// The windows are asked in the order of their oldest frames, each
    /// pacer handed its window's frames alone, oldest first. The first frame
    /// shown or dropped is answered with its place in the queue; when every
    /// window waits, the soonest of their times is, at place 0. A window
    /// waiting holds no other window's frames.
    fn pace(&mut self, now_ns: u64) -> Option<(usize, Pacing)> {
        let mut soonest: Option<u64> = None;
        for index in 0..self.queue.len() {
            let frame = &self.queue[index];
            if self
                .queue
                .iter()
                .take(index)
                .any(|before| Arc::ptr_eq(&before.att, &frame.att))
            {
                continue;
            }
            match self.ask(index, now_ns) {
                Some(Pacing::Defer(until_ns)) => {
                    soonest = Some(soonest.map_or(until_ns, |soonest| soonest.min(until_ns)));
                }
                Some(pacing) => return Some((index, pacing)),
                None => {}
            }
        }
        soonest.map(|until_ns| (0, Pacing::Defer(until_ns)))
    }

    /// What `att`'s pacer says of its oldest frame at `now_ns`, with that frame's place.
    ///
    /// `None` with none of `att`'s frames queued.
    fn pace_window(&mut self, att: &Arc<Attachment>, now_ns: u64) -> Option<(usize, Pacing)> {
        let index = self
            .queue
            .iter()
            .position(|frame| Arc::ptr_eq(&frame.att, att))?;
        Some((index, self.ask(index, now_ns)?))
    }

    /// What the pacer of the frame at `index`, its window's oldest, says of it at `now_ns`.
    fn ask(&mut self, index: usize, now_ns: u64) -> Option<Pacing> {
        let frame = &self.queue[index];
        let att = Arc::clone(&frame.att);
        let display = Display {
            refresh_ns: frame.clock.refresh_ns(),
            adaptive: att.display_adaptive(),
            path: att.compositing(),
        };
        let (waiting, count) = self.waiting_of(&att);
        self.note_window(&att);
        let window = self
            .windows
            .iter_mut()
            .find(|window| window.att.as_ptr() == Arc::as_ptr(&att))?;
        Some(window.pacer.schedule(&waiting[..count], display, now_ns))
    }

    /// The show thread commits `att`'s frame `seq`, as its pacer last chose.
    fn commit(&mut self, att: &Arc<Attachment>, seq: u64) {
        if let Some(window) = self
            .windows
            .iter_mut()
            .find(|window| window.att.as_ptr() == Arc::as_ptr(att))
        {
            window.pacer.commit(seq);
        }
    }

    /// The oldest queued frame, its slot marked showing.
    fn take_at(&mut self, index: usize) -> Option<ClockFrame> {
        let frame = self.queue.remove(index)?;
        let key = self.key();
        frame
            .att
            .clock_rings()
            .ring(key)
            .set_use(frame.slot, SlotUse::Showing);
        self.showing += 1;
        Some(frame)
    }

    /// Take this device's ring off `att`, or off every window for `None`, for the caller to drop.
    ///
    /// Each ring comes with its window, which the caller drops after this
    /// lock: the window may be the last hold on its record, whose drop frees
    /// other devices' rings too. Answers whether the device has a ring left.
    fn take_rings(&mut self, att: Option<&Arc<Attachment>>) -> (TakenRings, bool) {
        let key = self.key();
        let (taken, mut kept): (Vec<_>, Vec<_>) = self
            .windows
            .drain(..)
            .partition(|window| att.is_none_or(|att| window.att.as_ptr() == Arc::as_ptr(att)));
        kept.retain(|window| window.att.strong_count() > 0);
        self.windows = kept;
        let rings = taken
            .iter()
            .filter_map(|window| window.att.upgrade())
            .map(|window| {
                let ring = window.clock_rings().take(key);
                (window, ring)
            })
            .collect();
        (rings, !self.windows.is_empty())
    }
}

/// Commit the copy out of `frame`'s slot with `commit`, then free the slot.
///
/// The copy is counted first, for the idle wait, so its completion never
/// comes before its count. The slot is freed after the commit, so the next
/// pass into it, committed on the same queue as every pass and copy of the
/// ring, runs after the copy has read the slot: the slot texture is tracked
/// (made by `newTextureWithDescriptor:`, not on a heap), so Metal orders the
/// write after the read. A texture a resize replaces stays retained by the
/// copy's command buffer, which retains its references.
fn commit_copy(clock: &ClockState, frame: &ClockFrame, commit: impl FnOnce()) {
    clock.lock().copies += 1;
    commit();
    free_slot(clock, &frame.att, frame.slot);
}

/// Claim a slot of `att`'s ring for a frame of `size` and `format`, with its texture.
///
/// A free slot first, else the slot of the window's oldest frame the show
/// thread has not taken, which gives way: it leaves the queue and is traced
/// as overtaken. Its `Present` returned at its tick already. This is the one
/// place a frame is dropped for being behind: a frame the show thread took
/// is shown however late, so a backlog costs a refresh of latency per frame
/// in it and the ring bounds it. `Err` names why no slot could be had: every
/// slot is showing (`drop-full`), or no texture of that size and format
/// could be made (`drop-texture`). A slot whose texture is of another size
/// or format gets a new one, made with no lock held: the claimed slot is the
/// presenter's until it queues the frame, and only the presenter thread
/// gives a ring textures or takes them away. The old one stays alive in the
/// command buffers that encoded it.
pub fn claim(
    clock: &ClockState,
    att: &Arc<Attachment>,
    size: (u32, u32),
    format: MTLPixelFormat,
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<ClaimedSlot, &'static str> {
    let mut inner = clock.lock();
    clock.has_rings.store(true, Ordering::Relaxed);
    let (index, overtaken) = inner.claim_slot(att).inspect_err(|_| {
        mtld3d_shared::log_once_warn!(
            target: LOG_TARGET,
            "presenter: every clock slot of window {:#x} is being shown; the frame is dropped",
            att.hwnd(),
        );
    })?;
    let key = inner.key();
    let fitting = att
        .clock_rings()
        .ring(key)
        .fitting_texture(index, size, format);
    drop(inner);
    if let Some(overtaken) = overtaken {
        // A frame the pacer deferred may be the one that gave way: its wait ends.
        clock.changed.notify_all();
        log_drop(&overtaken, "drop-overtaken");
    }
    if let Some(texture) = fitting {
        return Ok((index, texture));
    }
    let created = SlotTexture::create(device, size, format);
    let Some(texture) = created.as_ref().and_then(SlotTexture::retained) else {
        free_slot(clock, att, index);
        return Err("drop-texture");
    };
    let replaced = created.and_then(|created| {
        let _inner = clock.lock();
        att.clock_rings().ring(key).install(index, created)
    });
    drop(replaced);
    Ok((index, texture))
}

/// Free `att`'s slot `slot` and wake the waiters on the state.
pub fn free_slot(clock: &ClockState, att: &Attachment, slot: usize) {
    clock.lock().free(att, slot);
    clock.changed.notify_all();
}

/// Hand `frame` to the show thread, which `record`'s first clocked frame starts.
///
/// A frame the thread cannot take, because it cannot start or the state
/// stopped, is dropped and its slot freed.
pub fn queue_frame(record: &Arc<DeviceRecord>, frame: ClockFrame) {
    let clock = &record.present().clock;
    if !ensure_thread(record) {
        finish(clock, frame, "drop-nothread");
        return;
    }
    let mut inner = clock.lock();
    if inner.stop {
        drop(inner);
        finish(clock, frame, "drop-stopped");
        return;
    }
    inner.queue.push_back(frame);
    drop(inner);
    clock.changed.notify_all();
}

/// Drop the frames the show thread has not taken, and wait until it shows none.
///
/// For `None`, an idle wait, every window's: nothing of a drained backlog is
/// shown, as nothing of the presenter's is, the frame being shown ends
/// within the layer's drawable timeout, and the wait lasts until every copy
/// committed has completed, as a present's retirement does for an
/// unclocked frame. For `Some(att)`, a window leaving the clock (a `Reset`
/// to `IMMEDIATE` or the key turned off), only that window's; the wait then
/// lasts until the time the last frame presented from its ring asked to be
/// shown at has passed, so no direct present into the window is shown
/// before it, and this device's ring on it is freed. That wait needs no copy
/// to complete: a direct present is committed after it on the same queue,
/// and its command buffer keeps the textures alive. A device with no ring on
/// any window costs a load; one with a ring elsewhere, two locks. A stop
/// ends the wait.
pub fn settle(clock: &ClockState, att: Option<&Arc<Attachment>>) {
    if att.is_some() && !clock.has_rings.load(Ordering::Relaxed) {
        return;
    }
    let mut inner = clock.lock();
    if let Some(att) = att {
        let key = inner.key();
        if att.clock_rings().get(key).is_none_or(ClockRing::is_idle) {
            return;
        }
    }
    let dropped = inner.drop_queued(att);
    // A frame the pacer deferred may be among them: its wait ends.
    clock.changed.notify_all();
    inner = clock
        .changed
        .wait_while(inner, |inner| {
            let copying = att.is_none() && inner.copies > 0;
            !inner.stop && (inner.showing(att) || copying)
        })
        .unwrap_or_else(PoisonError::into_inner);
    let mut rings = att.map_or_else(Vec::new, |att| {
        let (rings, left) = inner.take_rings(Some(att));
        clock.has_rings.store(left, Ordering::Relaxed);
        rings
    });
    drop(inner);
    let shown_until = rings
        .iter_mut()
        .find_map(|(_, ring)| ring.as_mut()?.take_shown_until());
    drop(rings);
    let outcome = if att.is_some() {
        "drop-unclocked"
    } else {
        "drop-idle"
    };
    for frame in &dropped {
        trace(frame.seq, frame.tick, outcome);
    }
    if let Some(shown_until) = shown_until {
        thread::sleep(shown_until.saturating_duration_since(Instant::now()));
    }
    if let Some(att) = att {
        log::debug!(
            target: LOG_TARGET,
            "presenter: window {:#x} left the present clock",
            att.hwnd(),
        );
    }
}

/// Stop the show thread and join it; the frames it has not taken are dropped.
///
/// Runs once the presenter thread is joined, so nothing queues a frame
/// meanwhile. A thread inside `nextDrawable` is joined once that call
/// returns, within the layer's timeout. Once it is joined, this device's
/// rings are taken off its windows and their textures freed; a copy still
/// running keeps its own retain on the texture it reads.
pub fn stop_and_join(clock: &ClockState) {
    let dropped = {
        let mut inner = clock.lock();
        inner.stop = true;
        inner.drop_queued(None)
    };
    clock.changed.notify_all();
    drop(dropped);
    let handle = clock
        .thread
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(handle) = handle
        && handle.join().is_err()
    {
        log::error!(target: LOG_TARGET, "presenter: the show thread panicked");
    }
    let (rings, _) = clock.lock().take_rings(None);
    clock.has_rings.store(false, Ordering::Relaxed);
    drop(rings);
}

/// The trace line of a clocked frame: its tick, how late now is, and its outcome.
///
/// `tick_us` is host time on the base of the `presented:` line's `t_us`,
/// which says when the display showed the same `seq`. A shown frame's
/// outcome adds its `nextDrawable` wait (`wait_us`) and its commit lead
/// (`lead_us`), the time from the commit to the show time it asked for.
pub fn trace(seq: u64, tick: Instant, outcome: &str) {
    if !log::log_enabled!(target: command::PRESENT_LOG_TARGET, log::Level::Trace) {
        return;
    }
    let (now, host_now) = host_clock_now();
    log::trace!(
        target: command::PRESENT_LOG_TARGET,
        "clock: seq={seq} tick_us={} late_us={} {outcome}",
        host_seconds_to_ns(host_seconds_at(tick, now, host_now)) / 1000,
        now.saturating_duration_since(tick).as_micros(),
    );
}

/// `drop-rate` when `clock` outruns the display and no refresh is free for `att`'s frame at `tick`.
///
/// Decided on the presenter, from the tick times alone, before the frame
/// claims a slot: a frame the display has no refresh for costs no pass and
/// no slot, so every frame of the clock reaches the rule and the frames it
/// lets through are a refresh apart; on the show thread it would see only
/// the frames a full ring left and pair adjacent ticks. A frame that passes
/// books its refresh
/// ([`Attachment::take_refresh`]), which stays booked if the frame is
/// dropped later.
pub fn rate_rule(att: &Attachment, clock: PresentClock, tick: Instant) -> Result<(), &'static str> {
    match clock.outrun_refresh() {
        Some(refresh)
            if !att.take_refresh(tick, refresh, Duration::from_nanos(clock.period_ns())) =>
        {
            Err("drop-rate")
        }
        _ => Ok(()),
    }
}

/// Start `record`'s show thread unless it runs; `false` when it cannot start, logged once.
///
/// A frame thread: every clocked frame's show time depends on it.
fn ensure_thread(record: &Arc<DeviceRecord>) -> bool {
    let mut thread = record
        .present()
        .clock
        .thread
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if thread.is_some() {
        return true;
    }
    let worker = Arc::clone(record);
    let queue = record.queue();
    let spawned = crate::scheduling::spawn("mtld3d-show", ThreadClass::Frame, move || {
        show_main(&worker, queue);
    });
    let started = spawned.map(|handle| *thread = Some(handle));
    drop(thread);
    match started {
        Ok(()) => true,
        Err(error) => {
            mtld3d_shared::log_once_warn!(
                target: LOG_TARGET,
                "presenter: cannot start the show thread for queue {:#x} ({error}); clocked \
                 frames are not shown",
                queue.raw(),
            );
            false
        }
    }
}

/// The show thread's body.
fn show_main(record: &Arc<DeviceRecord>, queue: MetalHandle<MTLCommandQueueKind>) {
    let Some(queue) = queue.into_retained() else {
        log::error!(target: LOG_TARGET, "presenter: show thread queue retain failed ({queue:#x})");
        return;
    };
    while objc2::rc::autoreleasepool(|_| show_frame(record, &queue)) {}
}

/// Choose a frame, wait for a drawable, choose again and show it; `false` once the state stopped.
///
/// The window's pacer is asked twice: once to know whose drawable to wait
/// for, and again with the drawable in hand, so a frame that went stale
/// while the layer held its drawables (the compositor holding them longer)
/// gives way to the newest. Only the second choice is committed.
fn show_frame(record: &Arc<DeviceRecord>, queue: &ProtocolObject<dyn MTLCommandQueue>) -> bool {
    let state = record.present();
    let clock = &state.clock;
    let Some(Chosen {
        att,
        layer,
        slot_size,
    }) = choose(clock)
    else {
        return false;
    };
    if att.window_occluded() && !state.present_occluded {
        if let Some((frame, _)) = take_for(clock, &att) {
            finish(clock, frame, "drop-occluded");
        }
        return true;
    }
    // Sized here, not on the presenter, which measures the layer but never
    // writes it: `setDrawableSize:` with a new size waits while another
    // thread is inside `nextDrawable` on the same layer, and that would hold
    // a frame's `Present` past its tick. Frames queued before a resize are
    // shown at their own size.
    apply_drawable_size(&layer, slot_size);
    let mut drawable_wait_ns: u64 = 0;
    let drawable = {
        let _wait = NanosSetTimer::start(&raw mut drawable_wait_ns);
        layer.nextDrawable()
    };
    super::note_stall_edge(&clock.stalled, drawable.is_none());
    let Some((frame, at)) = take_for(clock, &att) else {
        return true;
    };
    let Some(drawable) = drawable else {
        finish(clock, frame, "drop-nodrawable");
        return true;
    };
    if let Err(outcome) = show(record, queue, &frame, at, &drawable, drawable_wait_ns) {
        finish(clock, frame, outcome);
    }
    true
}

/// The window of the frame the show thread first chose, and what it needs for a drawable.
struct Chosen {
    att: Arc<Attachment>,
    layer: Retained<CAMetalLayer>,
    /// The width and height of the frame's slot, which the drawable is sized to.
    slot_size: (u32, u32),
}

/// Wait for a frame to show, and name its window, layer and slot size; `None` once stopped.
///
/// Each window's pacer is asked about its oldest frame: a frame one drops
/// is freed here and they are asked again, and a later time waits until
/// then or until the queue changes, a newer frame queued or the oldest
/// given way. The frame stays queued: [`take_for`] takes it, or a newer one.
fn choose(clock: &ClockState) -> Option<Chosen> {
    let mut inner = clock.lock();
    loop {
        inner = clock
            .changed
            .wait_while(inner, |inner| inner.queue.is_empty() && !inner.stop)
            .unwrap_or_else(PoisonError::into_inner);
        if inner.stop {
            return None;
        }
        let (_, host_now) = host_clock_now();
        let now_ns = host_seconds_to_ns(host_now);
        let Some((index, pacing)) = inner.pace(now_ns) else {
            continue;
        };
        match pacing {
            Pacing::Show(_) => {
                let key = inner.key();
                let frame = &inner.queue[index];
                let att = Arc::clone(&frame.att);
                let found = IntoRetainedLayer::into_retained(frame.layer)
                    .ok_or("drop-layer")
                    .and_then(|layer| {
                        let slot = att.clock_rings().ring(key).texture(frame.slot);
                        Ok((layer, slot.ok_or("drop-slot")?))
                    });
                let (layer, slot) = match found {
                    Ok(found) => found,
                    Err(outcome) => {
                        let frame = inner.queue.remove(index).expect("the frame asked about");
                        drop(inner);
                        finish(clock, frame, outcome);
                        inner = clock.lock();
                        continue;
                    }
                };
                let slot_size = (
                    u32::try_from(slot.width()).expect("a slot is made from a u32 size"),
                    u32::try_from(slot.height()).expect("a slot is made from a u32 size"),
                );
                return Some(Chosen {
                    att,
                    layer,
                    slot_size,
                });
            }
            Pacing::Discard => inner = discard(clock, inner, index),
            Pacing::Defer(until_ns) => {
                let wait = Duration::from_nanos(until_ns.saturating_sub(now_ns));
                inner = wait_for_change(clock, inner, wait);
            }
        }
    }
}

/// Take `att`'s frame to show now, with the time its pacer gives it; `None` with none left.
///
/// [`show`] commits it with its pacer once nothing can stop its present.
///
/// Its pacer is asked again: a frame it drops is freed and the next asked
/// about, and a later time is waited for. `None` once stopped, or once the
/// window has no frame queued (a claim or a settle took them).
fn take_for(clock: &ClockState, att: &Arc<Attachment>) -> Option<(ClockFrame, Instant)> {
    let mut inner = clock.lock();
    loop {
        if inner.stop {
            return None;
        }
        let (now, host_now) = host_clock_now();
        let now_ns = host_seconds_to_ns(host_now);
        let (index, pacing) = inner.pace_window(att, now_ns)?;
        match pacing {
            Pacing::Show(at_ns) => {
                let at = instant_at(at_ns, now, now_ns);
                return inner.take_at(index).map(|frame| (frame, at));
            }
            Pacing::Discard => inner = discard(clock, inner, index),
            Pacing::Defer(until_ns) => {
                let wait = Duration::from_nanos(until_ns.saturating_sub(now_ns));
                inner = wait_for_change(clock, inner, wait);
            }
        }
    }
}

/// Drop the queued frame at `index` as its pacer said, and wake the waits; the lock again.
fn discard<'a>(
    clock: &'a ClockState,
    mut inner: MutexGuard<'a, ClockInner>,
    index: usize,
) -> MutexGuard<'a, ClockInner> {
    let Some(frame) = inner.queue.remove(index) else {
        return inner;
    };
    inner.free(&frame.att, frame.slot);
    drop(inner);
    clock.changed.notify_all();
    log_drop(&frame, "drop-paced");
    tell_host(&frame.att, frame.tick_ns, frame.tick_ns, 0);
    drop(frame);
    clock.lock()
}

/// Wait up to `wait` for the queue to change or the state to stop.
///
/// A change is a frame queued or the oldest gone: shown, given way to a
/// newer frame at a claim ([`claim`]), or dropped by a settle ([`settle`]);
/// each notifies, so a pacer asked again sees the queue as it is.
fn wait_for_change<'a>(
    clock: &'a ClockState,
    inner: MutexGuard<'a, ClockInner>,
    wait: Duration,
) -> MutexGuard<'a, ClockInner> {
    let ends = inner.ends();
    clock
        .changed
        .wait_timeout_while(inner, wait, |inner| !inner.stop && inner.ends() == ends)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

/// The moment of host time `at_ns`, through one moment `now` read as `now_ns`.
fn instant_at(at_ns: u64, now: Instant, now_ns: u64) -> Instant {
    if at_ns >= now_ns {
        now.checked_add(Duration::from_nanos(at_ns - now_ns))
            .unwrap_or(now)
    } else {
        now.checked_sub(Duration::from_nanos(now_ns - at_ns))
            .unwrap_or(now)
    }
}

/// Copy `frame`'s slot onto a drawable of its layer and present it at the frame's time.
///
/// `Err` names why the frame is dropped instead. An occluded window gets no
/// drawable, as an unclocked present into it does not: `nextDrawable` would
/// wait out its timeout for every frame and hold up every other window's. A
/// frame is shown however late it is taken or gets its drawable: only the
/// presenter's claim drops a frame for being behind ([`claim`]).
/// The drawable was sized to the first frame chosen's slot before
/// `nextDrawable` ([`show_frame`]). The drawable is framebuffer-only, so the copy is a render pass
/// ([`command::encode_exact_copy`]); a drawable that does not fit the slot,
/// of another format after a display change, drops the frame and the next
/// one is written in the new format. The rate rule ([`rate_rule`]) ran
/// on the presenter before the frame got here. The buffer commits at once,
/// mostly a period or more before the frame's time; a commit near the tick
/// makes the display's intervals uneven. The commit frees the slot
/// ([`commit_copy`]). The buffer is not registered for the retirement
/// waits: an idle wait counts the copies in flight instead ([`settle`]).
fn show(
    record: &Arc<DeviceRecord>,
    queue: &ProtocolObject<dyn MTLCommandQueue>,
    frame: &ClockFrame,
    at: Instant,
    drawable: &ProtocolObject<dyn CAMetalDrawable>,
    drawable_wait_ns: u64,
) -> Result<(), &'static str> {
    let state = record.present();
    let key = state.clock.lock().key();
    let slot_texture = frame
        .att
        .clock_rings()
        .ring(key)
        .texture(frame.slot)
        .ok_or("drop-slot")?;
    let target = drawable.texture();
    let fits = slot_texture.width() == target.width()
        && slot_texture.height() == target.height()
        && slot_texture.pixelFormat() == target.pixelFormat();
    if !fits {
        return Err("drop-size");
    }
    let cb = diagnostics::command_buffer(queue).ok_or("drop-buffer")?;
    let label = objc2_foundation::NSString::from_str(&format!("mtld3d-show-{:#x}", frame.seq));
    cb.setLabel(Some(&label));
    if !command::encode_exact_copy(&cb, &slot_texture, &PresentTarget::whole(&target)) {
        return Err("drop-copy");
    }
    let (now, host_now) = host_clock_now();
    let show_target = at.max(now);
    let show_at = host_seconds_at(show_target, now, host_now);
    // When the copy completes on the GPU, the frame is ready: until then,
    // the commit's time.
    let ready_ns = Arc::new(AtomicU64::new(host_seconds_to_ns(host_now)));
    state.clock.lock().commit(&frame.att, frame.seq);
    report_when_shown(
        drawable,
        record,
        &frame.att,
        &Shown {
            seq: frame.seq,
            tick_ns: frame.tick_ns,
            target_ns: host_seconds_to_ns(show_at),
        },
        Arc::clone(&ready_ns),
    );
    cb.presentDrawable_atTime(ProtocolObject::from_ref(drawable), show_at);
    frame
        .att
        .clock_rings()
        .ring(key)
        .set_shown_until(show_target);
    command::note_drawable(
        drawable,
        record,
        frame.att.hwnd(),
        frame.seq,
        frame.source,
        drawable_wait_ns,
    );
    let owner = Arc::clone(record);
    let handler = RcBlock::new(
        move |cb: core::ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
            // SAFETY: Metal invokes the block with the completed buffer; the
            // pointer is valid for the handler's duration.
            let end = unsafe { cb.as_ref() }.GPUEndTime();
            if end > 0.0 {
                ready_ns.store(host_seconds_to_ns(end), Ordering::Relaxed);
            }
            owner.present().clock.copy_completed();
        },
    );
    // SAFETY: objc2 typed binding; Metal retains the block on registration,
    // so the local `handler` may drop when this returns.
    unsafe { cb.addCompletedHandler(RcBlock::as_ptr(&handler)) };
    if log::log_enabled!(target: command::PRESENT_LOG_TARGET, log::Level::Trace) {
        let lead_us = show_target.saturating_duration_since(now).as_micros();
        let outcome = format!(
            "shown wait_us={} lead_us={lead_us}",
            drawable_wait_ns / 1000
        );
        trace(frame.seq, frame.tick, &outcome);
    }
    commit_copy(&state.clock, frame, || cb.commit());
    Ok(())
}

/// A clocked frame on its way to the display, as its presented handler reports it.
struct Shown {
    /// The window's frame number.
    seq: u64,
    /// The tick its `Present` returned on, host-clock ns.
    tick_ns: u64,
    /// The time it was asked to be shown at, host-clock ns.
    target_ns: u64,
}

/// Tell the pacer of `att`'s frames, and the host, when the display showed `drawable`.
///
/// The drawable carries `frame`, ready at `ready_ns` once its copy completed.
/// The presented handler runs on a Metal thread once the drawable is shown
/// or dropped (`presentedTime` 0). Registered before the drawable is
/// presented, as Metal requires.
fn report_when_shown(
    drawable: &ProtocolObject<dyn CAMetalDrawable>,
    record: &Arc<DeviceRecord>,
    att: &Arc<Attachment>,
    frame: &Shown,
    ready_ns: Arc<AtomicU64>,
) {
    let &Shown {
        seq,
        tick_ns,
        target_ns,
    } = frame;
    let owner = Arc::clone(record);
    let window = Arc::downgrade(att);
    let hwnd = att.hwnd();
    let handler = RcBlock::new(
        move |shown: core::ptr::NonNull<ProtocolObject<dyn MTLDrawable>>| {
            // SAFETY: Metal invokes the block with the presented drawable;
            // the pointer is valid for the handler's duration.
            let shown_ns = host_seconds_to_ns(unsafe { shown.as_ref() }.presentedTime());
            owner.present().clock.report(
                window.as_ptr(),
                seq,
                shown_ns,
                ready_ns.load(Ordering::Relaxed),
            );
            if let Some(host) = mtld3d_core::native_host::get() {
                host.frame_shown(hwnd, tick_ns, target_ns, shown_ns);
            }
        },
    );
    // SAFETY: objc2 typed binding; Metal copies (retains) the block on
    // registration, so the local `handler` may drop when this returns.
    unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };
}

/// Tell a native host that `att`'s frame of `tick_ns` was shown at `shown_ns` (0: dropped).
fn tell_host(att: &Attachment, tick_ns: u64, target_ns: u64, shown_ns: u64) {
    if let Some(host) = mtld3d_core::native_host::get() {
        host.frame_shown(att.hwnd(), tick_ns, target_ns, shown_ns);
    }
}

/// Drop `frame` unshown: trace it, log the window's first drop, free its slot.
fn finish(clock: &ClockState, frame: ClockFrame, outcome: &str) {
    log_drop(&frame, outcome);
    tell_host(&frame.att, frame.tick_ns, frame.tick_ns, 0);
    free_slot(clock, &frame.att, frame.slot);
    drop(frame);
}

/// Trace a dropped frame, and log the first drop of its window.
fn log_drop(frame: &ClockFrame, outcome: &str) {
    trace(frame.seq, frame.tick, outcome);
    mtld3d_shared::log_once_info_by!(
        target: LOG_TARGET,
        key: frame.att.hwnd(),
        "presenter: window {:#x} dropped a clocked frame ({outcome}); later drops are traced \
         only",
        frame.att.hwnd(),
    );
}

#[cfg(test)]
mod tests;
