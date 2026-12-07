//! What the display did with each frame a device's present clock paced.
//!
//! A host that keeps frame times of its own wants to know, beside them, which
//! frames reached the screen and when. In the host-table build a device's
//! presenter records each frame its present clock paces: its tick, when it was
//! to be shown, and its drawable's `presentedTime`, or 0 when it never reached
//! the screen (a newer frame was due first, the display had no refresh for it,
//! or the display let it go). The host takes a device's records through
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

/// One device's records of what the display did with its clocked frames, oldest first.
///
/// The device's presenter adds to it, from its own thread and from Metal's
/// presented handlers; the host drains it from the thread that presents.
#[derive(Debug, Default)]
pub struct ShownQueue(Mutex<VecDeque<Shown>>);

impl ShownQueue {
    /// Record what the display did with a clocked frame.
    pub fn note(&self, record: Shown) {
        let mut shown = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if shown.len() >= CAPACITY {
            shown.pop_front();
        }
        shown.push_back(record);
    }

    /// Move up to `out.len()` records, oldest first, into `out`; the number moved.
    pub fn take(&self, out: &mut [Shown]) -> usize {
        let mut shown = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let n = out.len().min(shown.len());
        for (slot, record) in out.iter_mut().zip(shown.drain(..n)) {
            *slot = record;
        }
        drop(shown);
        n
    }
}
