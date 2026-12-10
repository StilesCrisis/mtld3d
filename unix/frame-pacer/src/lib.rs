//! A native host's frame pacer for mtld3d's present clock.
//!
//! Under `present.clock` the presenter holds each `Present` to its tick and
//! renders the frame into a ring slot; a show thread then shows the frames
//! waiting there, as a [`FramePacer`] decides: frame by frame, when each is
//! shown or whether it is dropped, told when the display showed it.
//! `Present` returns on its tick, whatever the pacer decides. Each device's
//! pacer is [`DefaultPacer`], which shows every frame at its tick plus a
//! fixed headroom, first in, first out, unless the host names its own.
//!
//! A host makes a [`HostTable`] from a function that gives each clocked
//! device its pacer, and passes it to libd3d9metal's
//! `mtld3d_set_frame_pacer` before it creates a device. The host and the
//! library are separately built binaries, so the table carries no Rust
//! types across: it holds this crate's own `extern "C"` functions, built
//! into the host, and an opaque pointer to the host's pacers. Both sides
//! use this crate, so neither writes that boundary by hand.
//!
//! All times are host-clock nanoseconds, the base of `CACurrentMediaTime`.

use core::ffi::c_void;

/// What happens to a clocked frame: a pacer's answer to `schedule`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pacing {
    /// Show it at this host time.
    ///
    /// The show thread copies the frame's ring slot onto a drawable and calls
    /// `presentDrawable atTime:` with this time, or with now if it has
    /// passed.
    Show(u64),
    /// Discard it unshown.
    ///
    /// The show thread frees its ring slot and asks again about the next
    /// waiting frame.
    Discard,
    /// Decide later: ask again about it at this host time, or sooner if a newer frame arrives.
    ///
    /// This is not a time to show it: the pacer is asked again then, and
    /// answers anew.
    Defer(u64),
}

/// Decides when a present clock's frames are shown.
///
/// One per clocked device, made when its show thread starts and dropped
/// when it ends. The presenter still holds each `Present` to its tick and
/// renders the frame into a ring slot; the pacer decides only what the
/// show thread does with the frames waiting in the ring. Both calls are
/// made under one lock, so they never run at once although they come from
/// different threads.
pub trait FramePacer: Send {
    /// When to show the oldest frame waiting, the one whose `Present` returned on `tick_ns`.
    ///
    /// The clock ticks every `period_ns` (0: unknown), it is `now_ns`, and
    /// `newer` says whether another frame waits behind it. Called on the
    /// show thread for the oldest frame in its queue: once when it reaches
    /// the front, and again when a `Defer` time passes or a newer frame is
    /// queued. The thread holds no drawable when it asks.
    /// Must not block: every clocked frame of the device waits behind it.
    fn schedule(&mut self, tick_ns: u64, period_ns: u64, newer: bool, now_ns: u64) -> Pacing;

    /// Report that the frame for `tick_ns` reached the screen at `shown_ns` (0: never).
    ///
    /// Called from the drawable's presented handler, on a Metal thread, with
    /// the drawable's `presentedTime`; 0 when the drawable was dropped before
    /// reaching the screen or the frame could not be shown at all. Called
    /// once for every frame it showed, never for one discarded.
    fn report(&mut self, tick_ns: u64, shown_ns: u64);
}

/// mtld3d's own pacer: each frame at its tick plus a fixed headroom, in order.
///
/// The show thread commits a frame as soon as it has a drawable, mostly a
/// period or more before the tick, so the time follows from the tick alone
/// and the commit's jitter does not pick the refresh. It drops nothing and
/// never waits: a frame taken after its time is shown at once.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPacer;

impl DefaultPacer {
    /// How long after its tick a frame asks to be shown, in ns: 4 ms.
    ///
    /// 6.25 ms is no steadier and 2.5 ms later to the screen.
    pub const HEADROOM_NS: u64 = 4_000_000;

    /// The headroom on a clock of `period_ns` (0: unknown): never more than one period.
    #[must_use]
    pub const fn headroom_ns(period_ns: u64) -> u64 {
        if period_ns == 0 || period_ns > Self::HEADROOM_NS {
            Self::HEADROOM_NS
        } else {
            period_ns
        }
    }
}

impl FramePacer for DefaultPacer {
    fn schedule(&mut self, tick_ns: u64, period_ns: u64, _newer: bool, _now_ns: u64) -> Pacing {
        Pacing::Show(tick_ns.saturating_add(Self::headroom_ns(period_ns)))
    }

    fn report(&mut self, _tick_ns: u64, _shown_ns: u64) {}
}

/// What a host's function gives each clocked device: its pacer.
type Make = dyn Fn() -> Box<dyn FramePacer> + Send + Sync;

/// The table's layout version; a library refuses a table of another.
const ABI: u32 = 1;

/// [`Pacing`] across the table.
const SHOW: u32 = 0;
const DISCARD: u32 = 1;
const DEFER: u32 = 2;

/// A host's pacers, as it passes them to `mtld3d_set_frame_pacer`.
///
/// Made in the host by [`HostTable::new`] and read in the library by
/// [`HostTable::pacers`]. Its fields are this crate's own and private: the
/// functions are the trampolines below, compiled into the host, and `user`
/// is the host's function that makes pacers. Copying the table copies only
/// those pointers.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostTable {
    abi: u32,
    make: unsafe extern "C" fn(user: *const c_void) -> *mut c_void,
    schedule: unsafe extern "C" fn(
        pacer: *mut c_void,
        tick_ns: u64,
        period_ns: u64,
        newer: bool,
        now_ns: u64,
        at_ns: *mut u64,
    ) -> u32,
    report: unsafe extern "C" fn(pacer: *mut c_void, tick_ns: u64, shown_ns: u64),
    destroy: unsafe extern "C" fn(pacer: *mut c_void),
    user: *const c_void,
}

impl HostTable {
    /// The table of a host whose `make` gives each clocked device its pacer.
    ///
    /// A host makes one table, once, at startup, and names it to
    /// `mtld3d_set_frame_pacer` before its first device; the library takes
    /// no second table. The table and `make` are never freed: the library
    /// keeps them for the rest of the process and calls `make` whenever a
    /// clocked device's show thread starts, so there is no moment when they
    /// could safely go. That is one small allocation per process. The pacers
    /// `make` returns are not kept: each is dropped when its device's show
    /// thread ends.
    #[must_use]
    pub fn new(make: impl Fn() -> Box<dyn FramePacer> + Send + Sync + 'static) -> &'static Self {
        let make: Box<Box<Make>> = Box::new(Box::new(make));
        Box::leak(Box::new(Self {
            abi: ABI,
            make: host_make,
            schedule: host_schedule,
            report: host_report,
            destroy: host_destroy,
            user: Box::into_raw(make).cast_const().cast(),
        }))
    }

    /// The host's pacers, for the library; `None` for a table of another layout version.
    #[must_use]
    pub const fn pacers(self) -> Option<Pacers> {
        if self.abi == ABI {
            Some(Pacers { table: self })
        } else {
            None
        }
    }
}

/// A host's pacers, as the library holds them: [`Pacers::make`] gives a device its own.
#[derive(Clone, Copy)]
pub struct Pacers {
    table: HostTable,
}

// SAFETY: the table holds only this crate's functions and a pointer to the
// host's function, which `HostTable::new` requires to be `Send + Sync`, so
// any thread may call them.
unsafe impl Send for Pacers {}
// SAFETY: a shared `Pacers` only calls the host's function, which is `Sync`.
unsafe impl Sync for Pacers {}

impl Pacers {
    /// A device's pacer, as the host's function gives it.
    #[must_use]
    pub fn make(&self) -> Box<dyn FramePacer> {
        // SAFETY: the table came from `HostTable::new` (the contract of
        // `mtld3d_set_frame_pacer`, which takes it), so `user` points at the
        // host's function, which is never freed (`HostTable::new`).
        let pacer = unsafe { (self.table.make)(self.table.user) };
        Box::new(Remote {
            table: self.table,
            pacer,
        })
    }
}

/// One device's pacer, made in the host and called through its table.
struct Remote {
    table: HostTable,
    pacer: *mut c_void,
}

// SAFETY: the host's pacer is `Send` (`FramePacer` requires it), and the
// table may be used from any thread, as for `Pacers`.
unsafe impl Send for Remote {}

impl FramePacer for Remote {
    fn schedule(&mut self, tick_ns: u64, period_ns: u64, newer: bool, now_ns: u64) -> Pacing {
        let mut at_ns = 0;
        // SAFETY: `pacer` came from `make` and is freed only when this
        // `Remote` drops; `&mut self` means no other call is using it now.
        // `at_ns` is a local the call may write.
        let kind = unsafe {
            (self.table.schedule)(
                self.pacer,
                tick_ns,
                period_ns,
                newer,
                now_ns,
                &raw mut at_ns,
            )
        };
        match kind {
            DISCARD => Pacing::Discard,
            DEFER => Pacing::Defer(at_ns),
            _ => Pacing::Show(at_ns),
        }
    }

    fn report(&mut self, tick_ns: u64, shown_ns: u64) {
        // SAFETY: as `schedule`.
        unsafe { (self.table.report)(self.pacer, tick_ns, shown_ns) };
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        // SAFETY: `pacer` came from `make`, and this drop is its last use.
        unsafe { (self.table.destroy)(self.pacer) };
    }
}

// The table's four functions. The table may not name a Rust type, so each
// takes the host's data as an untyped pointer and turns it back into the
// type it really is. The compiler cannot check that the pointer is the
// right one, so each function is `unsafe` and says which pointer it needs.

/// Make a device's pacer with the host's function, and return it as an untyped pointer.
///
/// # Safety
///
/// `user` must be the table's own `user`: the pointer to the host's
/// function that [`HostTable::new`] stored there, which is never freed.
unsafe extern "C" fn host_make(user: *const c_void) -> *mut c_void {
    // SAFETY: `user` points at the host's function (the caller's contract).
    let make = unsafe { &*user.cast::<Box<Make>>() };
    Box::into_raw(Box::new(make())).cast()
}

/// [`FramePacer::schedule`] through the table.
///
/// # Safety
///
/// `pacer` must be a pointer [`host_make`] returned that [`host_destroy`]
/// has not freed, and no other call may be using it. `at_ns` must point at
/// a `u64` this call may write.
unsafe extern "C" fn host_schedule(
    pacer: *mut c_void,
    tick_ns: u64,
    period_ns: u64,
    newer: bool,
    now_ns: u64,
    at_ns: *mut u64,
) -> u32 {
    // SAFETY: `pacer` is a live pacer from `host_make` that no other call is
    // using (the caller's contract).
    let pacer = unsafe { &mut *pacer.cast::<Box<dyn FramePacer>>() };
    let (kind, at) = match pacer.schedule(tick_ns, period_ns, newer, now_ns) {
        Pacing::Show(at) => (SHOW, at),
        Pacing::Discard => (DISCARD, 0),
        Pacing::Defer(at) => (DEFER, at),
    };
    // SAFETY: `at_ns` points at a `u64` this call may write (the caller's contract).
    unsafe { at_ns.write(at) };
    kind
}

/// [`FramePacer::report`] through the table.
///
/// # Safety
///
/// `pacer` must be as [`host_schedule`] needs it.
unsafe extern "C" fn host_report(pacer: *mut c_void, tick_ns: u64, shown_ns: u64) {
    // SAFETY: `pacer` is a live pacer from `host_make` that no other call is
    // using (the caller's contract).
    let pacer = unsafe { &mut *pacer.cast::<Box<dyn FramePacer>>() };
    pacer.report(tick_ns, shown_ns);
}

/// Drop a pacer [`host_make`] made.
///
/// # Safety
///
/// `pacer` must be a pointer [`host_make`] returned, freed nowhere else
/// and never used after this call.
unsafe extern "C" fn host_destroy(pacer: *mut c_void) {
    // SAFETY: `pacer` is the box `host_make` made, and this is its only free
    // (the caller's contract).
    drop(unsafe { Box::from_raw(pacer.cast::<Box<dyn FramePacer>>()) });
}

#[cfg(test)]
mod tests;
