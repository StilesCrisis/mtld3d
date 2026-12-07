//! The native side of the platform: `d3d9` linked with the unix side into one host library.
//!
//! The first `Direct3DCreate9`, `Direct3DCreate9Ex` or `Direct3DCreate8` (which
//! makes its `IDirect3D9` through `Direct3DCreate9`) does what `DllMain` does
//! under Wine, once. The host owns the process's signals, so no crash handler
//! is installed here. Where the native build does less, the items below answer
//! as the shared code's neutral case.
//!
//! This file is reached through a `path` attribute, so its children need one too.

use core::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
};
use std::{path::Path, sync::Once};

use mtld3d_core::{
    address_space::FreeSpace,
    capture_chord,
    native_host::{self, InstallError, NativeHost},
    page_box::PageSource,
    shared_texture::{RECORD_LEN, RecordReadError, ShareCreateError},
};
use mtld3d_lock_memory::{LockHeap, Reserve};
use mtld3d_shared::{Thunks, identity};
use mtld3d_types::{D3D_OK, D3DERR_INVALIDCALL, STATUS_NOT_SUPPORTED};

use crate::{LOG_TARGET, create9, create9_ex, surface::SurfaceDcSource};

#[path = "native/cursor.rs"]
pub mod cursor;
#[path = "native/fullscreen.rs"]
pub mod fullscreen;
#[path = "native/view.rs"]
mod view;

/// A native process is 64-bit and has no address space to run out of.
pub const ADDRESS_SPACE_WALKS: bool = false;

/// No texture is created shared: the native build has no D3DKMT to name it by.
pub const CREATES_SHARED_RESOURCES: bool = false;

/// The shared resource a texture would be named by, of which the native build creates none.
///
/// [`create_shared_resource`] never builds one, so no value of the type exists.
pub struct SharedResource {
    global: u32,
}

impl SharedResource {
    /// The D3DKMT global handle naming the resource.
    pub const fn global_handle(&self) -> u32 {
        self.global
    }
}

pub use fullscreen::{
    current_display_mode, enumerate_display_modes, is_maximized, primary_monitor,
    warn_if_dpi_scaled,
};
pub use view::{ask_missed_resize, client_size, is_device_window};

/// `Direct3DCreate9`: an `IDirect3D9`, after the process's one-time setup.
#[must_use]
#[unsafe(export_name = "Direct3DCreate9")]
pub extern "system" fn direct3d_create9(sdk_version: u32) -> *mut c_void {
    init_once();
    create9(sdk_version)
}

/// `Direct3DCreate9Ex`: an `IDirect3D9Ex`, after the process's one-time setup.
#[unsafe(export_name = "Direct3DCreate9Ex")]
pub extern "system" fn direct3d_create9_ex(sdk_version: u32, out: *mut *mut c_void) -> i32 {
    init_once();
    create9_ex(sdk_version, out)
}

/// `Direct3DCreate8`: an `IDirect3D8` over a new `IDirect3D9` of this library.
///
/// The D3D8 frontend is the `d3d8` crate, linked into this library; its
/// objects wrap this library's D3D9 objects as `d3d8.dll`'s wrap `d3d9.dll`'s,
/// and reach the `Reset` answer and the API lock through the same private
/// interface ([`crate::private_interface`]).
#[must_use]
#[unsafe(export_name = "Direct3DCreate8")]
pub extern "system" fn direct3d_create8(sdk_version: u32) -> *mut c_void {
    d3d8::create8(sdk_version, || {
        direct3d_create9(mtld3d_types::D3DSDK_VERSION)
    })
}

/// `mtld3d_set_lock_memory_source`: serve the memory `Lock` returns from the host's `reserve`.
///
/// `D3D_OK` once. `D3DERR_INVALIDCALL`, leaving Lock memory where it was,
/// for a null `reserve`, for a second call, and for a call after the first
/// `Direct3DCreate9`, `Direct3DCreate9Ex` or `Direct3DCreate8`, since page
/// boxes may exist by then. NATIVE.md gives the host the contract below.
///
/// # Safety
///
/// For the rest of the process, `reserve(user, len, align)` returns null or
/// the start of `len` bytes aligned to `align`, readable and writable,
/// that nothing else uses. It runs on a thread inside a d3d9 call with the
/// Lock heap's range lock held, so it must not call into the library or
/// wait for a thread that may be inside it.
#[unsafe(export_name = "mtld3d_set_lock_memory_source")]
pub unsafe extern "system" fn set_lock_memory_source(
    reserve: Option<Reserve>,
    user: *mut c_void,
) -> i32 {
    let Some(reserve) = reserve else {
        return D3DERR_INVALIDCALL;
    };
    // SAFETY: the caller's contract is the one the heap relies on.
    if unsafe { mtld3d_lock_memory::set_source(reserve, user) } {
        D3D_OK
    } else {
        D3DERR_INVALIDCALL
    }
}

/// `d3d9metal_init` succeeded.
const D3D9METAL_OK: i32 = 0;
/// `d3d9metal_init` was handed a null table.
const D3D9METAL_E_NULL: i32 = -1;
/// The table is too short or misses a required callback.
const D3D9METAL_E_INVALID: i32 = -2;
/// A table is installed already.
const D3D9METAL_E_ALREADY: i32 = -3;

/// `d3d9metal_init`: install a host's table, for a host-table build (`include/d3d9metal.h`).
///
/// Before the first `Direct3DCreate9`.
///
/// # Safety
///
/// `host` is null or points at a `D3D9MetalHost` whose `size` bytes are
/// readable and whose callbacks and pointers keep the contract the header
/// states for the rest of the process.
#[unsafe(export_name = "d3d9metal_init")]
pub unsafe extern "C" fn d3d9metal_init(host: *const NativeHost) -> i32 {
    if host.is_null() {
        return D3D9METAL_E_NULL;
    }
    // SAFETY: the caller's contract, which `install` restates.
    match unsafe { native_host::install(host) } {
        Ok(()) => {}
        Err(InstallError::TooShort | InstallError::MissingCallback) => return D3D9METAL_E_INVALID,
        Err(InstallError::AlreadyInstalled) => return D3D9METAL_E_ALREADY,
    }
    D3D9METAL_OK
}

/// `d3d9metal_set_present_clock`: the rate a game-fullscreen device's present clock runs at.
///
/// `num / den` nanoseconds a tick; `0, 0` for none. A device created or reset
/// after it takes it ([`mtld3d_core::native_host::set_host_clock`]).
#[unsafe(export_name = "d3d9metal_set_present_clock")]
pub extern "C" fn d3d9metal_set_present_clock(num: u64, den: u64) {
    mtld3d_core::native_host::set_host_clock(num, den);
}

/// Run `f` on the device `device` names, under its API lock, when it is one of this library's.
///
/// `None` for a null `device` and for an object whose vtable is not this
/// library's device's: a host's exports take a device it got from the game.
///
/// # Safety
///
/// `device` is null or a live COM object.
unsafe fn with_own_device<R>(
    device: *mut c_void,
    f: impl FnOnce(&mut crate::device::DeviceInner) -> R,
) -> Option<R> {
    if device.is_null() {
        return None;
    }
    // SAFETY: a COM object's first field is its vtable pointer; the caller
    // passes a live object.
    let vtbl = unsafe { device.cast::<*const c_void>().read() };
    if !core::ptr::eq(
        vtbl,
        (&raw const crate::device::DIRECT3D_DEVICE9_VTBL).cast(),
    ) {
        return None;
    }
    let _api = crate::device::device_api_lock(device);
    // SAFETY: the vtable makes `device` a live `Direct3DDevice9`.
    let obj = unsafe { mtld3d_shared::InPtrMut::<crate::device::Direct3DDevice9>::opt(device) }?;
    Some(f(obj.inner()))
}

/// `d3d9metal_present_tick`: the tick `device`'s last `Present` returned on under the host's clock.
///
/// Host-clock nanoseconds (`mach_absolute_time`'s base); 0 when that
/// `Present` had none, and for a `device` that is null or no device of this
/// library.
///
/// # Safety
///
/// `device` is null or a live COM object.
#[must_use]
#[unsafe(export_name = "d3d9metal_present_tick")]
pub unsafe extern "C" fn d3d9metal_present_tick(device: *mut c_void) -> u64 {
    // SAFETY: the caller's contract is `with_own_device`'s.
    unsafe { with_own_device(device, |dev| dev.host_present_tick_mut().get()) }.unwrap_or(0)
}

/// `d3d9metal_take_presented`: what the display did with the frames `device`'s present clock paced.
///
/// Moves up to `cap` records, oldest first, into `out` and returns how many:
/// each frame's tick, when it was to be shown, and its `presentedTime`, 0
/// when it was not shown (`mtld3d_shared::host_shown`). 0 for a `device`
/// that is null or no device of this library.
///
/// # Safety
///
/// `device` is null or a live COM object; `out` is null or valid for `cap`
/// writes of `D3D9MetalShown`.
#[unsafe(export_name = "d3d9metal_take_presented")]
pub unsafe extern "C" fn d3d9metal_take_presented(
    device: *mut c_void,
    out: *mut mtld3d_shared::host_shown::Shown,
    cap: u32,
) -> u32 {
    if out.is_null() || cap == 0 {
        return 0;
    }
    let cap = usize::try_from(cap).expect("a u32 fits a 64-bit usize");
    // SAFETY: the caller guarantees `out` holds `cap` records.
    let out = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    let take = |dev: &mut crate::device::DeviceInner| {
        // SAFETY: a live device's own record handle, as `take_host_shown` requires.
        unsafe { mtld3d_unix::take_host_shown(dev.record_handle(), out) }
    };
    // SAFETY: the caller's contract is `with_own_device`'s.
    let taken = unsafe { with_own_device(device, take) };
    u32::try_from(taken.unwrap_or(0)).expect("at most cap records")
}

/// `d3d9metal_set_overlay`: the host draws over each presented frame at the drawable's resolution.
///
/// `draw(user, command_buffer, texture)` runs on the presenter thread for every
/// present, after the frame is scaled onto the drawable and before it is
/// presented (`mtld3d_shared::host_overlay`). A null `draw` removes it.
///
/// # Safety
///
/// `draw`, when not null, must stay callable from the presenter thread, with
/// `user`, until it is replaced or removed.
#[unsafe(export_name = "d3d9metal_set_overlay")]
pub unsafe extern "C" fn d3d9metal_set_overlay(
    draw: Option<mtld3d_shared::host_overlay::OverlayFn>,
    user: *mut c_void,
) {
    mtld3d_shared::host_overlay::set(draw, user);
}

/// `d3d9metal_d3d8_device9`: the `IDirect3DDevice9` under a D3D8 device, with a reference.
///
/// `D3D_OK` and the device in `*out`, which the host releases. A null `out`,
/// and a `device8` that is null or no D3D8 device of this library, are
/// `D3DERR_INVALIDCALL`, the latter with `*out` set to null. The D3D8 device
/// shares the D3D9 device's count, so the reference keeps both alive.
///
/// # Safety
///
/// `device8` is null or a live COM object; `out` is null or writable.
#[unsafe(export_name = "d3d9metal_d3d8_device9")]
pub unsafe extern "C" fn d3d9metal_d3d8_device9(
    device8: *mut c_void,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return D3DERR_INVALIDCALL;
    }
    let device9 = d3d8::device9_of(device8);
    // SAFETY: `out` is non-null and, per the caller's contract, writable.
    unsafe { out.write(device9.unwrap_or(core::ptr::null_mut())) };
    if device9.is_some() {
        D3D_OK
    } else {
        D3DERR_INVALIDCALL
    }
}

/// `d3d9metal_set_present_params_hook`: the host's hook on every device's present parameters.
///
/// The hook runs around every `CreateDevice`, `CreateDeviceEx`, `Reset`,
/// `ResetEx` and `CreateAdditionalSwapChain`, those the Direct3D 8 frontend
/// makes included ([`mtld3d_core::native_host::around_present_params`]). A
/// null `hook` removes it.
///
/// # Safety
///
/// `hook`, when not null, must stay callable with `user` from any thread that
/// creates or resets a device or creates a swap chain, until it is replaced
/// or removed.
#[unsafe(export_name = "d3d9metal_set_present_params_hook")]
pub unsafe extern "C" fn d3d9metal_set_present_params_hook(
    hook: Option<mtld3d_core::native_host::PresentParamsHookFn>,
    user: *mut c_void,
) {
    // SAFETY: the caller's contract is the setter's.
    unsafe { mtld3d_core::native_host::set_present_params_hook(hook, user) };
}

/// Where Lock memory comes from: the host's source once named, else the global allocator.
pub fn lock_pages() -> PageSource {
    if mtld3d_lock_memory::has_source() {
        PageSource::Heap(&LockHeap)
    } else {
        PageSource::Global
    }
}

/// Run the unix side's handler for `code`, linked into the same library.
///
/// # Safety
///
/// `args` points at a live params struct of the thunk `code` names; the
/// handler casts it back to that type.
pub unsafe fn dispatch_unix_call(code: u32, args: *mut c_void) -> i32 {
    let handler =
        mtld3d_unix::DISPATCH_TABLE[usize::try_from(code).expect("a u32 thunk code fits usize")];
    // A host-table host is told around every thunk but the logger's: a thunk
    // is where the API side waits (backpressure at `Present`, the frame
    // latency bound, read-backs, `Reset`, teardown).
    let logger = code == Thunks::WriteLog as u32
        || code == Thunks::InitLogger as u32
        || code == Thunks::OpenLog as u32;
    let host = native_host::get().filter(|_| !logger);
    if let Some(host) = host {
        host.blocking_begin();
    }
    // SAFETY: the caller's contract is the handler's.
    let status = unsafe { handler(args) };
    if let Some(host) = host {
        host.blocking_end();
    }
    status
}

/// Nothing to pin: the host links the library and never unloads it under a device.
pub const fn note_create_device() {}

/// A native executable has no PE version resource.
pub const fn main_image_version_blob() -> Option<Vec<u16>> {
    None
}

/// Host paths are already the unix side's, so a UTF-8 path is passed on as it is.
pub fn unix_path(path: &Path) -> Option<String> {
    path.to_str().map(str::to_owned)
}

/// Whether the capture chord was pressed since the previous poll, by any device.
///
/// Read through a host table's `key_down`; with no table, or no callback, every
/// key is up and the chord never fires, which the setup logs.
pub fn capture_hotkey_pressed() -> bool {
    /// The capture key's state at the previous poll, by any device.
    ///
    /// The resource is process-wide: the host's keyboard is one for every
    /// device, so one latch turns one press into one request.
    static CAPTURE_KEY_DOWN_LAST: AtomicBool = AtomicBool::new(false);
    let Some(host) = native_host::get().filter(|host| host.has_key_down()) else {
        return false;
    };
    let down = host.key_down(capture_chord::CAPTURE_KEY);
    let was_down = CAPTURE_KEY_DOWN_LAST.swap(down, Ordering::Relaxed);
    capture_chord::chord_pressed(was_down, down, |modifier| {
        host.key_down(modifier.virtual_key())
    })
}

/// No display driver names the adapter: the LUID is zero.
pub const fn adapter_luid() -> (u32, i32) {
    (0, 0)
}

/// The native build has no D3DKMT device to query a shared resource with.
///
/// # Errors
///
/// [`RecordReadError::NoDevice`] with `STATUS_NOT_SUPPORTED`, always.
pub const fn shared_resource_runtime_data(
    _global: u32,
) -> Result<[u8; RECORD_LEN], RecordReadError> {
    Err(RecordReadError::NoDevice {
        status: STATUS_NOT_SUPPORTED,
    })
}

/// The native build has no D3DKMT device to create a shared resource on.
///
/// # Errors
///
/// [`ShareCreateError::NoDevice`] with `STATUS_NOT_SUPPORTED`, always.
pub const fn create_shared_resource(
    _record: &[u8; RECORD_LEN],
) -> Result<SharedResource, ShareCreateError> {
    Err(ShareCreateError::NoDevice {
        status: STATUS_NOT_SUPPORTED,
    })
}

/// An arm64 thread has no x87 control word to set.
pub const fn apply_device_control_word(_behavior_flags: u32) {}

/// Exclusive fullscreen is not offered: `CreateDevice` and `Reset` refuse `Windowed = FALSE`.
pub const fn exclusive_fullscreen() -> bool {
    false
}

/// No Windows performance counter: a native host has no `QueryPerformanceCounter` to share.
pub const fn performance_counter() -> Option<(u64, u64)> {
    None
}

/// No log thread starts: the unix side's logger writes every line itself.
pub const fn acquire_logger() {}

/// No log thread to stop.
pub const fn release_logger() {}

/// A native build has no loader lock.
pub const fn caller_holds_loader_lock() -> bool {
    false
}

/// No regions: the native build does not walk its address space.
pub const fn free_space() -> FreeSpace {
    FreeSpace::new()
}

/// The address-space map a native build logs.
pub fn address_space_map() -> String {
    String::from("not walked in the native build")
}

/// The device context `GetDC` hands out; the native build never holds one.
#[derive(Clone, Copy)]
pub struct SurfaceDc {
    dc: *mut c_void,
}

impl SurfaceDc {
    /// No DC held, the only value the native build makes.
    pub const NULL: Self = Self {
        dc: core::ptr::null_mut(),
    };

    /// The `HDC` `GetDC` hands the application.
    pub const fn handle(&self) -> *mut c_void {
        self.dc
    }
}

/// `GetDC` has no GDI to wrap the pixels in, so it is refused, which is logged once.
pub fn surface_dcs() -> bool {
    mtld3d_shared::log_once_warn!(
        target: LOG_TARGET,
        "IDirect3DSurface9::GetDC: the native build has no GDI device context → INVALIDCALL"
    );
    false
}

/// No DC; [`surface_dcs`] refuses `GetDC` before it gets here, so this only logs at debug.
///
/// # Safety
///
/// None beyond the Win32 implementation's contract: `source` is only logged.
pub unsafe fn create_surface_dc(source: &SurfaceDcSource) -> Option<SurfaceDc> {
    log::debug!(
        target: LOG_TARGET,
        "IDirect3DSurface9::GetDC ({}x{}, format {}, pitch {}, pixels at {:p}): no device \
         context in the native build",
        source.width,
        source.height,
        source.format,
        source.pitch,
        source.memory,
    );
    None
}

/// Nothing to destroy: no DC is ever created.
pub const fn destroy_surface_dc(_held: SurfaceDc) {}

/// Close the Lock memory source, install the logger and name this build, once per process.
///
/// Both sides share one `log` crate in this build, so the logger the unix
/// side's `InitLogger` installs serves `d3d9` too. The source closes first,
/// on every call, so no page box exists before the source is final.
fn init_once() {
    /// The one-time setup has run.
    ///
    /// The resource is process-wide: one logger and one set of trace gates.
    static INIT: Once = Once::new();
    let host_lock_memory = mtld3d_lock_memory::seal();
    INIT.call_once(|| {
        crate::log_location::init_logger();
        mtld3d_core::perf::init_tracking_enabled();
        mtld3d_core::state_trace::init_enabled();
        let id = identity::image_id();
        let id = id.as_deref().unwrap_or("no-image-id");
        log::info!(
            target: LOG_TARGET,
            "d3d9 {} {id} linked into the host as {}",
            identity::BUILD,
            identity::ARCH,
        );
        if native_host::get().is_some_and(NativeHost::has_key_down) {
            log::info!(
                target: LOG_TARGET,
                "capture: the hotkey chord is read through the host's key_down",
            );
        } else {
            log::info!(
                target: LOG_TARGET,
                "capture: the hotkey chord is not read in the native build without a host key_down",
            );
        }
        log::info!(
            target: LOG_TARGET,
            "Lock memory: {}",
            if host_lock_memory {
                "from the host's source"
            } else {
                "from the global allocator"
            },
        );
    });
}
