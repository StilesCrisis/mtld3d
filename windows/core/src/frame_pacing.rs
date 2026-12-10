//! A host's frame pacer: when the present clock's frames are shown.
//!
//! Under `present.clock` the presenter holds each `Present` to its tick and
//! renders the frame into a ring slot; the show thread then shows the frames
//! waiting in the ring. With no pacer it shows each at its tick plus a fixed
//! headroom, first in, first out. A native host that names a pacer
//! (`mtld3d_set_frame_pacer`) decides instead, frame by frame, when each is
//! shown or whether it is dropped, and is told when the display showed it.
//! The game-facing side does not change: `Present` still returns on its
//! tick, whatever the pacer decides.
//!
//! All times are host-clock nanoseconds, the base of `CACurrentMediaTime`.

use core::ffi::c_void;
use std::sync::{Mutex, PoisonError};

/// The host's pacer functions, named once by `mtld3d_set_frame_pacer`.
///
/// A static because the caller has no object to reach: the host names its
/// pacer before it creates a device, as it names its Lock memory source,
/// and each clocked device's show thread makes its own pacer from it. Set
/// once and only read after; the pacers it makes are each device's own.
static HOST_PACER: Mutex<Option<PacerFns>> = Mutex::new(None);

/// When a clocked frame is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// Show it at this host time.
    ///
    /// The show thread copies the frame's ring slot onto a drawable and calls
    /// `presentDrawable atTime:` with this time, or with now if it has
    /// passed.
    At(u64),
    /// Drop it unshown.
    ///
    /// The show thread frees its ring slot and asks again about the next
    /// waiting frame.
    Drop,
    /// Ask again at this host time, or sooner if a newer frame arrives.
    ///
    /// The show thread keeps the frame queued and waits on its condition
    /// variable with this deadline, which the presenter signals when it
    /// queues a frame.
    Later(u64),
}

/// Decides when a present clock's frames are shown.
///
/// One per clocked device, made when its show thread starts. The presenter
/// thread still holds each `Present` to its tick and renders the frame into
/// a ring slot; the pacer decides only what the show thread does with the
/// frames waiting in the ring. Both calls are made under one lock, so they
/// never run at once although they come from different threads.
pub trait FramePacer: Send {
    /// When to show the oldest frame waiting, the one whose `Present` returned on `tick_ns`.
    ///
    /// It is `now_ns`, and `newer` says whether another frame waits behind
    /// it. Called on the show thread (`mtld3d-show`) for the oldest frame in its
    /// queue: once when it reaches the front, and again when a `Later`
    /// deadline passes or a newer frame is queued. The thread holds no
    /// drawable when it asks, so `nextDrawable` is called only for a frame
    /// scheduled `At` a time. Must not block: every clocked frame of the
    /// device waits behind it.
    fn schedule(&mut self, tick_ns: u64, newer: bool, now_ns: u64) -> Schedule;

    /// Report that the frame for `tick_ns` reached the screen at `shown_ns` (0: never).
    ///
    /// Called from the drawable's presented handler, on a Metal thread rather
    /// than the show thread, with the drawable's `presentedTime`; 0 when the
    /// drawable was dropped before reaching the screen or the frame could
    /// not be shown at all. Called once for every frame scheduled `At` a
    /// time, never for one scheduled `Drop`.
    fn report(&mut self, tick_ns: u64, shown_ns: u64);
}

/// A host's pacer, as `mtld3d_set_frame_pacer` names it.
///
/// `create(user)` makes the pacer of one clocked device (null: that device
/// keeps the default), `schedule` and `report` are [`FramePacer`]'s calls on
/// it, and `destroy` frees it when the device's show thread ends. `schedule`
/// returns [`SCHEDULE_AT`], [`SCHEDULE_DROP`] or [`SCHEDULE_LATER`], writing
/// the time to `*at_ns` for the first and last. A null function refuses the
/// whole pacer ([`install`]).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostPacerFns {
    pub create: Option<CreateFn>,
    pub schedule: Option<ScheduleFn>,
    pub report: Option<ReportFn>,
    pub destroy: Option<DestroyFn>,
    pub user: *mut c_void,
}

/// [`HostPacerFns::create`].
pub type CreateFn = unsafe extern "C" fn(user: *mut c_void) -> *mut c_void;
/// [`HostPacerFns::schedule`].
pub type ScheduleFn = unsafe extern "C" fn(
    pacer: *mut c_void,
    tick_ns: u64,
    newer: bool,
    now_ns: u64,
    at_ns: *mut u64,
) -> u32;
/// [`HostPacerFns::report`].
pub type ReportFn = unsafe extern "C" fn(pacer: *mut c_void, tick_ns: u64, shown_ns: u64);
/// [`HostPacerFns::destroy`].
pub type DestroyFn = unsafe extern "C" fn(pacer: *mut c_void);

/// A host's pacer functions, every one present.
#[derive(Clone, Copy)]
struct PacerFns {
    create: CreateFn,
    schedule: ScheduleFn,
    report: ReportFn,
    destroy: DestroyFn,
    user: *mut c_void,
}

// SAFETY: `install`'s contract: the host's functions may be called from any
// thread.
unsafe impl Send for PacerFns {}

/// [`HostPacerFns::schedule`]'s answer for [`Schedule::At`].
pub const SCHEDULE_AT: u32 = 0;
/// [`HostPacerFns::schedule`]'s answer for [`Schedule::Drop`].
pub const SCHEDULE_DROP: u32 = 1;
/// [`HostPacerFns::schedule`]'s answer for [`Schedule::Later`].
pub const SCHEDULE_LATER: u32 = 2;

/// One device's pacer that a host made.
struct HostPacer {
    fns: PacerFns,
    pacer: *mut c_void,
}

// SAFETY: as `PacerFns`; the pacer is called one call at a time, under
// the lock its device keeps it in.
unsafe impl Send for HostPacer {}

impl FramePacer for HostPacer {
    fn schedule(&mut self, tick_ns: u64, newer: bool, now_ns: u64) -> Schedule {
        let mut at_ns = 0;
        // SAFETY: `install`'s contract; `at_ns` is a live local.
        let kind =
            unsafe { (self.fns.schedule)(self.pacer, tick_ns, newer, now_ns, &raw mut at_ns) };
        decode(kind, at_ns, tick_ns)
    }

    fn report(&mut self, tick_ns: u64, shown_ns: u64) {
        // SAFETY: `install`'s contract.
        unsafe { (self.fns.report)(self.pacer, tick_ns, shown_ns) };
    }
}

impl Drop for HostPacer {
    fn drop(&mut self) {
        // SAFETY: `install`'s contract; `create` made it and nothing calls it after.
        unsafe { (self.fns.destroy)(self.pacer) };
    }
}

/// The schedule a host's `kind` and `at_ns` name; an unknown kind shows the frame on its tick.
#[must_use]
pub fn decode(kind: u32, at_ns: u64, tick_ns: u64) -> Schedule {
    match kind {
        SCHEDULE_AT => Schedule::At(at_ns),
        SCHEDULE_DROP => Schedule::Drop,
        SCHEDULE_LATER => Schedule::Later(at_ns),
        _ => {
            mtld3d_shared::log_once_warn!(
                target: "mtld3d::core::frame_pacing",
                "frame pacer: schedule answered {kind}, none of 0 (at), 1 (drop), 2 (later); \
                 its frames are shown on their ticks",
            );
            Schedule::At(tick_ns)
        }
    }
}

/// Name the host's pacer; `false`, keeping the first, for a null function or a second call.
///
/// # Safety
///
/// For the rest of the process, `fns`' functions may be called from any
/// thread: `create` with `fns.user`, the others with a pointer `create`
/// returned, which `destroy` ends. They return without blocking or calling
/// into the library.
pub unsafe fn install(fns: HostPacerFns) -> bool {
    let (Some(create), Some(schedule), Some(report), Some(destroy)) =
        (fns.create, fns.schedule, fns.report, fns.destroy)
    else {
        return false;
    };
    let mut host = HOST_PACER.lock().unwrap_or_else(PoisonError::into_inner);
    if host.is_some() {
        return false;
    }
    *host = Some(PacerFns {
        create,
        schedule,
        report,
        destroy,
        user: fns.user,
    });
    true
}

/// A new device's pacer, or `None` for the default: no host pacer, or its `create` declined.
#[must_use]
pub fn create() -> Option<Box<dyn FramePacer>> {
    let fns = (*HOST_PACER.lock().unwrap_or_else(PoisonError::into_inner))?;
    // SAFETY: `install`'s contract.
    let pacer = unsafe { (fns.create)(fns.user) };
    if pacer.is_null() {
        return None;
    }
    Some(Box::new(HostPacer { fns, pacer }))
}

#[cfg(test)]
mod tests;
