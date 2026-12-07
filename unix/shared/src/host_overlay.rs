//! The host's overlay: drawn over each presented frame at the drawable's own resolution.
//!
//! A native host that draws a user interface of its own over the game (a
//! settings panel, a frame-time graph) would otherwise draw it into the back
//! buffer through D3D9, at the game's resolution, and the present then scales
//! it with the game: a 640x480 game makes its text a few pixels tall, enlarged
//! and resampled. The host's `d3d9metal_set_overlay` installs a callback the
//! presenter runs for every frame it presents, after the frame is scaled onto
//! the drawable and before `presentDrawable`, with the frame's command buffer
//! and the drawable's texture, so the host encodes its own render pass at the
//! size the screen shows. No callback, the default, leaves every present as it
//! was.

use core::ffi::c_void;
use std::sync::{Mutex, PoisonError};

/// `draw(user, command_buffer, texture)`: the frame's command buffer and its drawable's texture.
///
/// The command buffer is an `id<MTLCommandBuffer>` and the texture an `id<MTLTexture>`.
pub type OverlayFn =
    unsafe extern "C" fn(user: *mut c_void, command_buffer: *mut c_void, texture: *mut c_void);

/// The installed callback with its `user` pointer, as an address.
///
/// A static because the caller has no object to reach: the host installs it
/// whenever it likes, before or after any device exists, and every device's
/// presenter reads it at each present.
static OVERLAY: Mutex<Option<(OverlayFn, usize)>> = Mutex::new(None);

/// Install `draw` with `user` (`None`: remove it).
pub fn set(draw: Option<OverlayFn>, user: *mut c_void) {
    *OVERLAY.lock().unwrap_or_else(PoisonError::into_inner) = draw.map(|f| (f, user as usize));
}

/// The installed callback and its `user` pointer.
#[must_use]
pub fn get() -> Option<(OverlayFn, *mut c_void)> {
    let overlay = *OVERLAY.lock().unwrap_or_else(PoisonError::into_inner);
    overlay.map(|(f, user)| (f, user as *mut c_void))
}
