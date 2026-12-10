//! A host's frame pacer: when the present clock's frames are shown.
//!
//! The pacer itself, and the table a host passes to name it, are
//! [`mtld3d_frame_pacer`]'s, which a host builds against too. This module
//! keeps the table `mtld3d_set_frame_pacer` names and makes each clocked
//! device's pacer from it. With none named, each frame is shown at its tick
//! plus a fixed headroom.

use std::sync::{Mutex, PoisonError};

use mtld3d_frame_pacer::Pacers;
pub use mtld3d_frame_pacer::{FramePacer, HostTable, Schedule};

/// The host's pacers, named once by `mtld3d_set_frame_pacer`.
///
/// A static because the caller has no object to reach: the host names its
/// pacer before it creates a device, as it names its Lock memory source,
/// and each clocked device's show thread makes its own pacer from it. Set
/// once and only read after; the pacers it makes are each device's own.
static HOST_PACERS: Mutex<Option<Pacers>> = Mutex::new(None);

/// Name the host's pacers; `false`, keeping the first, for another layout or a second call.
pub fn install(table: HostTable) -> bool {
    let Some(pacers) = table.pacers() else {
        return false;
    };
    let mut host = HOST_PACERS.lock().unwrap_or_else(PoisonError::into_inner);
    if host.is_some() {
        return false;
    }
    *host = Some(pacers);
    true
}

/// A new device's pacer, or `None` for the default: no host pacer, or none for this device.
#[must_use]
pub fn create() -> Option<Box<dyn FramePacer>> {
    let pacers = (*HOST_PACERS.lock().unwrap_or_else(PoisonError::into_inner))?;
    pacers.make()
}

#[cfg(test)]
mod tests;
