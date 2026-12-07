//! What the display did with each frame the host's present clock paced.
//!
//! A host that keeps frame times of its own wants to know, beside them, which
//! frames reached the screen and when. The presenter records each frame a
//! present clock paces in the host-table build: its tick, when it was to be
//! shown, and its drawable's `presentedTime`, or 0 when it never reached the
//! screen (a newer frame was due first, the display had no refresh for it, or
//! the display let it go). The host takes the records through
//! `d3d9metal_take_presented` and finds each frame by its tick, which
//! `d3d9metal_present_tick` gave it when the frame's `Present` returned.

use std::{
    collections::VecDeque,
    sync::{Mutex, PoisonError},
};

#[cfg(test)]
mod tests;

/// A frame a present clock paced, as the display took it.
///
/// `#[repr(C)]`: the host reads these through `d3d9metal_take_presented`, as
/// `D3D9MetalShown` in `include/d3d9metal.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shown {
    /// The tick its `Present` returned on, host-clock nanoseconds.
    pub tick_ns: u64,
    /// When it was to be shown (`presentDrawable atTime:`), host-clock nanoseconds.
    pub present_at_ns: u64,
    /// When the display showed it.
    ///
    /// `presentedTime`, in `CACurrentMediaTime` seconds; 0 when it was not
    /// shown.
    pub presented_s: f64,
}

/// The records a host has not taken yet, at most this many (the oldest go first).
pub const CAPACITY: usize = 4096;

/// What the display did with the clocked frames, oldest first.
///
/// A static because the caller has no object to reach: the host drains it
/// through `d3d9metal_take_presented`, which names no device, while every
/// device's presenter adds to it.
static SHOWN: Mutex<VecDeque<Shown>> = Mutex::new(VecDeque::new());

/// Record what the display did with a clocked frame.
pub fn note(record: Shown) {
    let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if shown.len() >= CAPACITY {
        shown.pop_front();
    }
    shown.push_back(record);
}

/// Move up to `out.len()` records, oldest first, into `out`; the number moved.
pub fn take(out: &mut [Shown]) -> usize {
    let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let n = out.len().min(shown.len());
    for (slot, record) in out.iter_mut().zip(shown.drain(..n)) {
        *slot = record;
    }
    drop(shown);
    n
}
