//! The native side of `d3d8`: linked into `libd3d9.dylib` beside the D3D9 device.
//!
//! The D3D9 side is no concern of this file: `d3d9`'s `platform/native.rs`
//! exports `Direct3DCreate8` and passes [`crate::create8`] the
//! [`crate::Direct3D9Backend`] of its own functions.

use core::ffi::c_void;

unsafe extern "C" {
    /// The C library's allocator, which the host frees from with `free`.
    fn malloc(bytes: usize) -> *mut c_void;
}

/// Nothing to keep loaded: this code is part of `libd3d9.dylib`, which the host keeps.
///
/// The PE build pins `d3d8.dll` because a device's objects point into it;
/// here they point into the library the D3D9 device lives in, which outlives
/// every device as it does without D3D8.
pub const fn pin_image() {}

/// `text` as a NUL-terminated string from `malloc`.
///
/// The caller frees it with `free`. Null if the allocator has no room.
pub fn heap_string(text: &str) -> *mut c_void {
    // SAFETY: a C library function; a failed allocation returns null, which is checked.
    let block = unsafe { malloc(text.len() + 1) }.cast::<u8>();
    if !block.is_null() {
        // SAFETY: `block` holds `text.len() + 1` bytes, fresh from the
        // allocator, so it overlaps nothing; a byte copy assumes no alignment.
        unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), block, text.len()) };
        // SAFETY: `text.len()` is the last of the block's bytes.
        let end = unsafe { block.add(text.len()) };
        // SAFETY: `end` is inside the block, and a byte has no alignment.
        unsafe { end.write(0) };
    }
    block.cast::<c_void>()
}
