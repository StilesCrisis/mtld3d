//! A native host's frame pacer for mtld3d's present clock.
//!
//! Under `present.clock` the presenter holds each `Present` to its tick and
//! renders the frame into a ring slot; a show thread then shows the frames
//! waiting there. By default it shows each at its tick plus a fixed
//! headroom, first in, first out. A host that implements [`FramePacer`]
//! decides instead, frame by frame, when each is shown or whether it is
//! dropped, and is told when the display showed it. `Present` still
//! returns on its tick, whatever the pacer decides.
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
    Later(u64),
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
    /// It is `now_ns`, and `newer` says whether another frame waits behind
    /// it. Called on the show thread for the oldest frame in its queue: once
    /// when it reaches the front, and again when a `Later` time passes or a
    /// newer frame is queued. The thread holds no drawable when it asks.
    /// Must not block: every clocked frame of the device waits behind it.
    fn schedule(&mut self, tick_ns: u64, newer: bool, now_ns: u64) -> Schedule;

    /// Report that the frame for `tick_ns` reached the screen at `shown_ns` (0: never).
    ///
    /// Called from the drawable's presented handler, on a Metal thread, with
    /// the drawable's `presentedTime`; 0 when the drawable was dropped before
    /// reaching the screen or the frame could not be shown at all. Called
    /// once for every frame scheduled `At` a time, never for one dropped.
    fn report(&mut self, tick_ns: u64, shown_ns: u64);
}

/// What a host's function gives each clocked device: its pacer, or `None` for the default.
type Make = dyn Fn() -> Option<Box<dyn FramePacer>> + Send + Sync;

/// The table's layout version; a library refuses a table of another.
const ABI: u32 = 1;

/// [`HostTable`]'s answers to `schedule`.
const AT: u32 = 0;
const DROP: u32 = 1;
const LATER: u32 = 2;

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
        newer: bool,
        now_ns: u64,
        at_ns: *mut u64,
    ) -> u32,
    report: unsafe extern "C" fn(pacer: *mut c_void, tick_ns: u64, shown_ns: u64),
    destroy: unsafe extern "C" fn(pacer: *mut c_void),
    user: *const c_void,
}

impl HostTable {
    /// The table of a host whose `make` gives each clocked device its pacer (`None`: the default).
    ///
    /// The table and `make` live for the rest of the process, as
    /// libd3d9metal keeps them once named. `make` runs on each clocked
    /// device's show thread as it starts.
    #[must_use]
    pub fn new(
        make: impl Fn() -> Option<Box<dyn FramePacer>> + Send + Sync + 'static,
    ) -> &'static Self {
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

// SAFETY: the table's functions are this crate's trampolines over a `Send +
// Sync` function and `Send` pacers ([`HostTable::new`]), so they may be
// called from any thread; its pointers are only passed back to them.
unsafe impl Send for Pacers {}
// SAFETY: as `Send`: a shared `Pacers` only calls `make`, which takes `&`.
unsafe impl Sync for Pacers {}

impl Pacers {
    /// A device's pacer, or `None` when the host gives this device the default.
    #[must_use]
    pub fn make(&self) -> Option<Box<dyn FramePacer>> {
        // SAFETY: `user` is the `Box<Make>` `HostTable::new` leaked for
        // `make`, which `pacers` checked by the table's layout version.
        let pacer = unsafe { (self.table.make)(self.table.user) };
        if pacer.is_null() {
            return None;
        }
        Some(Box::new(Remote {
            table: self.table,
            pacer,
        }))
    }
}

/// One device's pacer, made in the host and called through its table.
struct Remote {
    table: HostTable,
    pacer: *mut c_void,
}

// SAFETY: as `Pacers`; the host's pacer is `Send`.
unsafe impl Send for Remote {}

impl FramePacer for Remote {
    fn schedule(&mut self, tick_ns: u64, newer: bool, now_ns: u64) -> Schedule {
        let mut at_ns = 0;
        // SAFETY: `pacer` came from `make`, and `destroy` has not run; `at_ns`
        // is a live local.
        let kind =
            unsafe { (self.table.schedule)(self.pacer, tick_ns, newer, now_ns, &raw mut at_ns) };
        match kind {
            DROP => Schedule::Drop,
            LATER => Schedule::Later(at_ns),
            _ => Schedule::At(at_ns),
        }
    }

    fn report(&mut self, tick_ns: u64, shown_ns: u64) {
        // SAFETY: as `schedule`.
        unsafe { (self.table.report)(self.pacer, tick_ns, shown_ns) };
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        // SAFETY: `pacer` came from `make`; nothing calls it after this.
        unsafe { (self.table.destroy)(self.pacer) };
    }
}

/// The host's `make` through the table: a pacer boxed for the other calls, or null.
///
/// # Safety
///
/// `user` is the `Box<Make>` [`HostTable::new`] leaked.
unsafe extern "C" fn host_make(user: *const c_void) -> *mut c_void {
    // SAFETY: the caller's contract; the box lives for the process.
    let make = unsafe { &*user.cast::<Box<Make>>() };
    make().map_or(core::ptr::null_mut(), |pacer| {
        Box::into_raw(Box::new(pacer)).cast()
    })
}

/// [`FramePacer::schedule`] through the table.
///
/// # Safety
///
/// `pacer` came from [`host_make`] and is not destroyed; `at_ns` is writable.
unsafe extern "C" fn host_schedule(
    pacer: *mut c_void,
    tick_ns: u64,
    newer: bool,
    now_ns: u64,
    at_ns: *mut u64,
) -> u32 {
    // SAFETY: the caller's contract; the library calls one pacer one call
    // at a time.
    let pacer = unsafe { &mut *pacer.cast::<Box<dyn FramePacer>>() };
    let (kind, at) = match pacer.schedule(tick_ns, newer, now_ns) {
        Schedule::At(at) => (AT, at),
        Schedule::Drop => (DROP, 0),
        Schedule::Later(at) => (LATER, at),
    };
    // SAFETY: the caller's contract.
    unsafe { at_ns.write(at) };
    kind
}

/// [`FramePacer::report`] through the table.
///
/// # Safety
///
/// As [`host_schedule`]'s `pacer`.
unsafe extern "C" fn host_report(pacer: *mut c_void, tick_ns: u64, shown_ns: u64) {
    // SAFETY: the caller's contract.
    let pacer = unsafe { &mut *pacer.cast::<Box<dyn FramePacer>>() };
    pacer.report(tick_ns, shown_ns);
}

/// Drop a pacer [`host_make`] made.
///
/// # Safety
///
/// As [`host_schedule`]'s `pacer`; it is not used again.
unsafe extern "C" fn host_destroy(pacer: *mut c_void) {
    // SAFETY: the caller's contract: the box `host_make` leaked, once.
    drop(unsafe { Box::from_raw(pacer.cast::<Box<dyn FramePacer>>()) });
}

#[cfg(test)]
mod tests;
