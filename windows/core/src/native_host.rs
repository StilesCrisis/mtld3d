//! The host application a native build runs inside, in place of Wine.
//!
//! The host-table build (`make native-host`, `cfg(native_host)`) is the native
//! build (`make native-d3d`) for a host that owns its windows as handles of
//! its own rather than `NSView`s, and its display modes. What the native build
//! reads from `AppKit`, the host provides here through one table of callbacks,
//! installed once by `d3d9metal_init` before the first `Direct3DCreate9`
//! (`docs/NATIVE_HOST.md`):
//!
//! - the `CAMetalLayer` behind a window handle, and the window's size;
//! - a notification around every wait the layer makes on the caller's thread;
//! - the adapter identity, the shader cache directory and the display modes;
//! - the application's `QueryPerformanceCounter` at a display time, for the
//!   present statistics;
//! - the keyboard, for the frame-dump chord.
//!
//! [`NativeHost`] is the C layout of `D3D9MetalHost` in
//! `include/d3d9metal.h`, field for field; the header owns the contract.

use core::{
    ffi::{CStr, c_char, c_void},
    ptr::NonNull,
    sync::atomic::{AtomicPtr, Ordering},
};

/// The host's table, installed once and never removed.
///
/// A static on the process-wide argument: one process has one host
/// application, which every interface and device of the process serves, and
/// the page allocator behind every `PageBox` is that host's.
static HOST: AtomicPtr<NativeHost> = AtomicPtr::new(core::ptr::null_mut());

/// `D3D9MetalHost::metal_layer`: the `CAMetalLayer` behind a window, and its size in pixels.
pub type MetalLayerFn = unsafe extern "C" fn(
    user: *mut c_void,
    hwnd: *mut c_void,
    w: *mut u32,
    h: *mut u32,
) -> *mut c_void;
/// `D3D9MetalHost::blocking_begin` and `blocking_end`.
pub type BlockingFn = unsafe extern "C" fn(user: *mut c_void);

/// `D3D9MetalHost::performance_counter`: the application's `QueryPerformanceCounter` at a time.
pub type PerformanceCounterFn = unsafe extern "C" fn(user: *mut c_void, media_time: f64) -> u64;
/// `D3D9MetalHost::key_down`: whether a key, by Windows virtual-key code, is held.
pub type KeyDownFn = unsafe extern "C" fn(user: *mut c_void, vkey: i32) -> i32;

/// `D3D9MetalHost::screen_adaptive`: whether the window's screen refreshes adaptively.
pub type ScreenAdaptiveFn = unsafe extern "C" fn(user: *mut c_void) -> i32;

/// One display mode a native host reports, `D3D9MetalDisplayMode` in the header.
#[repr(C)]
pub struct NativeDisplayMode {
    pub width: u32,
    pub height: u32,
    /// Refresh rate in Hz; 0 is read as 60.
    pub refresh_hz: u32,
}

/// The host's callbacks, the C layout of `D3D9MetalHost`.
///
/// `size` is the byte size of the caller's struct, so a host built against an
/// older header passes a shorter one: [`install`] copies that much into a
/// zeroed table, and every field past it reads as absent.
#[repr(C)]
pub struct NativeHost {
    pub size: u32,
    pub user: *mut c_void,
    pub metal_layer: Option<MetalLayerFn>,
    pub blocking_begin: Option<BlockingFn>,
    pub blocking_end: Option<BlockingFn>,
    pub vendor_id: u16,
    pub device_id: u16,
    pub cache_dir: *const c_char,
    /// Display modes the adapter reports, in the host's order; null for the default list.
    pub modes: *const NativeDisplayMode,
    pub mode_count: u32,
    /// The application's `QueryPerformanceCounter` at a `CACurrentMediaTime` time; absent for none.
    pub performance_counter: Option<PerformanceCounterFn>,
    /// Whether a key is held, for `GetAsyncKeyState`; absent reads every key as up.
    pub key_down: Option<KeyDownFn>,
    /// Whether the window's screen refreshes adaptively; absent reads as a fixed rate.
    pub screen_adaptive: Option<ScreenAdaptiveFn>,
}

// The C layout `d3d9metal.h` declares, on the 64-bit hosts the build serves.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::offset_of!(NativeHost, user) == 8);
    assert!(core::mem::offset_of!(NativeHost, metal_layer) == 16);
    assert!(core::mem::offset_of!(NativeHost, blocking_end) == 32);
    assert!(core::mem::offset_of!(NativeHost, vendor_id) == 40);
    assert!(core::mem::offset_of!(NativeHost, device_id) == 42);
    assert!(core::mem::offset_of!(NativeHost, cache_dir) == 48);
    assert!(core::mem::offset_of!(NativeHost, modes) == 56);
    assert!(core::mem::offset_of!(NativeHost, mode_count) == 64);
    assert!(core::mem::offset_of!(NativeHost, performance_counter) == 72);
    assert!(core::mem::offset_of!(NativeHost, key_down) == 80);
    assert!(core::mem::offset_of!(NativeHost, screen_adaptive) == 88);
    assert!(size_of::<NativeHost>() == 96);
};

/// The display mode a host that names none reports, in pixels and Hz.
pub const DEFAULT_MODE: (u32, u32, u32) = (1920, 1080, 60);

/// Why [`install`] refused a table.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallError {
    /// `size` is smaller than the fields every host has to provide.
    TooShort,
    /// `metal_layer` is null.
    MissingCallback,
    /// A table is installed already.
    AlreadyInstalled,
}

impl NativeHost {
    /// The `CAMetalLayer` behind window handle `hwnd` and its size, `None` when the host has none.
    #[must_use]
    pub fn metal_layer(&self, hwnd: usize) -> Option<(NonNull<c_void>, u32, u32)> {
        let call = self.metal_layer?;
        let hwnd = core::ptr::without_provenance_mut::<c_void>(hwnd);
        let mut width = 0;
        let mut height = 0;
        // SAFETY: `install`'s contract: the callback stays callable for the
        // process and accepts any window handle; both out-params are locals.
        let layer = unsafe { call(self.user, hwnd, &raw mut width, &raw mut height) };
        NonNull::new(layer).map(|layer| (layer, width, height))
    }

    /// Tell the host the calling thread is about to wait inside the layer.
    pub fn blocking_begin(&self) {
        if let Some(call) = self.blocking_begin {
            // SAFETY: `install`'s contract.
            unsafe { call(self.user) };
        }
    }

    /// Tell the host the wait [`Self::blocking_begin`] announced is over.
    pub fn blocking_end(&self) {
        if let Some(call) = self.blocking_end {
            // SAFETY: `install`'s contract.
            unsafe { call(self.user) };
        }
    }

    /// The PCI vendor and device ids the adapter identifier reports, `None` for each zero.
    #[must_use]
    pub fn pci_ids(&self) -> (Option<u16>, Option<u16>) {
        let vendor = Some(self.vendor_id).filter(|id| *id != 0);
        let device = Some(self.device_id).filter(|id| *id != 0);
        (vendor, device)
    }

    /// The directory the shader cache lives in, `None` when the host names none.
    #[must_use]
    pub fn cache_dir(&self) -> Option<&str> {
        let dir = Some(self.cache_dir).filter(|dir| !dir.is_null())?;
        // SAFETY: `install`'s contract: a non-null `cache_dir` is a NUL-terminated
        // string that outlives the process's devices.
        unsafe { CStr::from_ptr(dir) }.to_str().ok()
    }

    /// The display modes as `(width, height, refresh_hz)`, the default mode when the host has none.
    #[must_use]
    pub fn display_modes(&self) -> Vec<(u32, u32, u32)> {
        let modes = self.modes;
        let (false, Ok(count @ 1..)) = (modes.is_null(), usize::try_from(self.mode_count)) else {
            return vec![DEFAULT_MODE];
        };
        // SAFETY: `install`'s contract: `modes` names `mode_count` modes that
        // outlive the process's interfaces.
        let modes = unsafe { core::slice::from_raw_parts(modes, count) };
        modes
            .iter()
            .filter(|mode| mode.width != 0 && mode.height != 0)
            .map(|mode| {
                let hz = if mode.refresh_hz == 0 {
                    60
                } else {
                    mode.refresh_hz
                };
                (mode.width, mode.height, hz)
            })
            .collect()
    }

    /// The application's `QueryPerformanceCounter` at `media_time`; `None` when the host has none.
    ///
    /// `media_time` is on `CACurrentMediaTime`'s clock, the one a drawable's
    /// `presentedTime` reads.
    #[must_use]
    pub fn performance_counter(&self, media_time: f64) -> Option<u64> {
        let call = self.performance_counter?;
        // SAFETY: `install`'s contract: the callback stays callable from any
        // thread for the process.
        Some(unsafe { call(self.user, media_time) })
    }

    /// Whether the host installed a `key_down`, so its keyboard can be read.
    #[must_use]
    pub const fn has_key_down(&self) -> bool {
        self.key_down.is_some()
    }

    /// Whether the key with Windows virtual-key code `vkey` is held.
    ///
    /// Every key reads as up when the host installed no `key_down`.
    #[must_use]
    pub fn key_down(&self, vkey: i32) -> bool {
        // SAFETY: `install`'s contract: the callback stays callable from any
        // thread for the process.
        self.key_down
            .is_some_and(|call| unsafe { call(self.user, vkey) } != 0)
    }

    /// Whether the window's screen refreshes adaptively, as a `ProMotion` panel does.
    ///
    /// A fixed rate when the host installed no `screen_adaptive`.
    #[must_use]
    pub fn screen_adaptive(&self) -> bool {
        // SAFETY: `install`'s contract: the callback stays callable from any
        // thread for the process.
        self.screen_adaptive
            .is_some_and(|call| unsafe { call(self.user) } != 0)
    }
}

/// Install the host's table for the rest of the process.
///
/// The table is copied, so the caller's struct may go away afterwards; the
/// fields past the caller's `size` read as absent.
///
/// # Errors
///
/// [`InstallError`] when the table is too short, misses a required callback,
/// or a table is installed already.
///
/// # Safety
///
/// `host` points at `host.size` readable bytes laid out as `NativeHost`. Its
/// callbacks are callable from any thread for the rest of the process, and
/// `cache_dir` and `modes`, when set, stay valid for the rest of the process.
pub unsafe fn install(host: *const NativeHost) -> Result<(), InstallError> {
    const REQUIRED: usize = core::mem::offset_of!(NativeHost, modes);
    let mut table = NativeHost {
        size: 0,
        user: core::ptr::null_mut(),
        metal_layer: None,
        blocking_begin: None,
        blocking_end: None,
        vendor_id: 0,
        device_id: 0,
        cache_dir: core::ptr::null(),
        modes: core::ptr::null(),
        mode_count: 0,
        performance_counter: None,
        key_down: None,
        screen_adaptive: None,
    };
    // SAFETY: the caller's contract makes `size` readable first.
    let size = unsafe { core::ptr::read_unaligned(host.cast::<u32>()) };
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    if size < REQUIRED {
        return Err(InstallError::TooShort);
    }
    let copied = size.min(size_of::<NativeHost>());
    // SAFETY: `copied` bytes are readable at `host` per the caller's contract
    // and fit `table`; every bit pattern the caller's C struct holds is a valid
    // `NativeHost` (nullable pointers and integers).
    unsafe {
        core::ptr::copy_nonoverlapping(host.cast::<u8>(), (&raw mut table).cast::<u8>(), copied);
    }
    table.size = u32::try_from(copied).unwrap_or(u32::MAX);
    if table.metal_layer.is_none() {
        return Err(InstallError::MissingCallback);
    }
    let leaked = Box::into_raw(Box::new(table));
    HOST.compare_exchange(
        core::ptr::null_mut(),
        leaked,
        Ordering::AcqRel,
        Ordering::Acquire,
    )
    .map(|_| ())
    .map_err(|_| {
        // SAFETY: the exchange failed, so `leaked` was never published.
        drop(unsafe { Box::from_raw(leaked) });
        InstallError::AlreadyInstalled
    })
}

/// The installed host, `None` before `d3d9metal_init` (and in every other build).
#[must_use]
pub fn get() -> Option<&'static NativeHost> {
    let host = HOST.load(Ordering::Acquire);
    // SAFETY: a non-null value is the leaked table `install` published, never freed.
    unsafe { host.as_ref() }
}

/// Which call a present-parameters hook runs around, its `kind` argument.
#[repr(i32)]
pub enum PresentParamsCall {
    /// `IDirect3D9::CreateDevice` or `IDirect3D9Ex::CreateDeviceEx`.
    CreateDevice = 0,
    /// `IDirect3DDevice9::Reset` or `IDirect3DDevice9Ex::ResetEx`.
    Reset = 1,
    /// `IDirect3DDevice9::CreateAdditionalSwapChain`.
    CreateAdditionalSwapChain = 2,
}

/// A host's hook on the present parameters of every device and swap chain made or reset.
///
/// `d3d9metal_set_present_params_hook` in `include/d3d9metal.h`:
/// `hook(user, kind, device, pp9, focus, mode, after)`, with `after` 0 just
/// before the call, where the host may change `*pp9` and replace `*mode`, and
/// 1 just after it returns, where the host puts back what it changed. `mode`
/// is the address of the Ex calls' display-mode pointer, null for the others.
pub type PresentParamsHookFn = unsafe extern "C" fn(
    user: *mut c_void,
    kind: i32,
    device: *mut c_void,
    pp9: *mut c_void,
    focus: *mut c_void,
    mode: *mut *mut c_void,
    after: i32,
);

/// The installed present-parameters hook and its `user`, as an address.
///
/// A static on the process-wide argument, as [`HOST`]: one process has one
/// host application, which sets the hook once for every device the process
/// makes, through Direct3D 9 or the Direct3D 8 frontend on it.
static PRESENT_PARAMS_HOOK: std::sync::Mutex<Option<(PresentParamsHookFn, usize)>> =
    std::sync::Mutex::new(None);

/// Install the host's present-parameters hook, or remove it with `None`.
///
/// # Safety
///
/// `hook`, when not `None`, must stay callable with `user` from any thread
/// that creates or resets a device or creates a swap chain, until it is
/// replaced or removed.
pub unsafe fn set_present_params_hook(hook: Option<PresentParamsHookFn>, user: *mut c_void) {
    *PRESENT_PARAMS_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        hook.map(|hook| (hook, user as usize));
}

/// The present clock's period a host set, `num / den` ns; `(0, 0)` while it sets none.
///
/// A static on the process-wide argument, as [`HOST`]: one process has one
/// host application, whose rate applies to every device the game makes
/// fullscreen through it.
static HOST_CLOCK: std::sync::Mutex<(u64, u64)> = std::sync::Mutex::new((0, 0));

/// Set the host's present-clock period, `num / den` ns; `(0, 0)` for none.
pub fn set_host_clock(num: u64, den: u64) {
    *HOST_CLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = (num, den);
}

fn host_clock() -> Option<crate::present_clock::ClockPeriod> {
    let (num, den) = *HOST_CLOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::present_clock::ClockPeriod::from_ns(num, den)
}

/// The host clock a present-parameters call carries to the device it makes or resets.
#[derive(Clone, Copy)]
enum CallHostClock {
    /// No such call is running on the thread: a device keeps the clock it has.
    Outside,
    /// The call's host clock.
    ///
    /// `None` when the game asked for a windowed device, or the host set no
    /// clock.
    Inside(Option<crate::present_clock::ClockPeriod>),
}

std::thread_local! {
    /// The host clock of the present-parameters call running on this thread.
    ///
    /// A thread-local on the call-scoped argument: it lives only for the call
    /// [`around_present_params`] wraps, which runs on this thread, and carries
    /// to the device that call makes or resets what the game asked for before
    /// the host changed its parameters.
    static CALL_HOST_CLOCK: core::cell::Cell<CallHostClock> =
        const { core::cell::Cell::new(CallHostClock::Outside) };
}

/// The host clock for the device the running present-parameters call makes or resets.
///
/// `None` outside such a call, where a device keeps the clock it has;
/// `Some(None)` when the game asked for a windowed device, or the host set
/// no clock.
#[must_use]
pub fn host_clock_for_call() -> Option<Option<crate::present_clock::ClockPeriod>> {
    match CALL_HOST_CLOCK.with(core::cell::Cell::get) {
        CallHostClock::Outside => None,
        CallHostClock::Inside(clock) => Some(clock),
    }
}

/// The tick a device's last `Present` returned on under the host's clock (0: none).
///
/// A host reads it (`d3d9metal_present_tick`) to find the frame among the
/// records of what the display did with it.
#[derive(Debug, Default)]
pub struct HostPresentTick(u64);

impl HostPresentTick {
    /// Note the tick the device's `Present` returns on; 0 when the host's clock does not pace it.
    pub const fn note(&mut self, tick_ns: u64) {
        self.0 = tick_ns;
    }

    /// The tick the device's last `Present` returned on; 0 for none.
    #[must_use]
    pub const fn get(&self) -> u64 {
        self.0
    }
}

/// What a present-parameters call hands the hook.
pub struct PresentParamsSite {
    pub kind: PresentParamsCall,
    /// The `IDirect3DDevice9` the call is on; null for `CreateDevice`.
    pub device: *mut c_void,
    /// The caller's `D3DPRESENT_PARAMETERS`.
    pub pp9: *mut c_void,
    /// The display-mode pointer of an Ex call, which may be null; `None` for the others.
    pub mode: Option<*mut c_void>,
}

/// Run `call` between the host hook's two calls, handing it the display mode the hook left.
///
/// `call` gets the mode pointer an Ex call goes on with, null for the others.
///
/// Without a hook, which every build but the host-table one has, or for null
/// parameters, `call` runs alone with the caller's mode and `focus` is not
/// asked for. The hook runs on the calling thread, inside a device's API lock
/// for the calls on a device, as every device entry point holds it.
pub fn around_present_params(
    site: PresentParamsSite,
    focus: impl FnOnce() -> *mut c_void,
    call: impl FnOnce(*mut c_void) -> i32,
) -> i32 {
    let installed = *PRESENT_PARAMS_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some((hook, user)) = installed.filter(|_| !site.pp9.is_null()) else {
        return call(site.mode.unwrap_or(core::ptr::null_mut()));
    };
    // What the game asked for, before the hook may make it windowed.
    // SAFETY: `pp9` is the caller's live, non-null parameters.
    let game_fullscreen = !matches!(site.kind, PresentParamsCall::CreateAdditionalSwapChain)
        && unsafe { (*site.pp9.cast::<mtld3d_types::D3DPRESENT_PARAMETERS>()).windowed } == 0;
    let user = user as *mut c_void;
    let focus = focus();
    let kind = site.kind as i32;
    let mut mode = site.mode.unwrap_or(core::ptr::null_mut());
    // Only an Ex call has a mode to replace, null or not; the others hand the
    // hook no slot, which is how it tells them apart.
    let slot = if site.mode.is_some() {
        &raw mut mode
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: `set_present_params_hook`'s contract keeps the hook callable
    // with `user`; `pp9` is the caller's live parameters and `slot` null or a
    // live local.
    unsafe { hook(user, kind, site.device, site.pp9, focus, slot, 0) };
    // The host sets its clock from the hook, so it is read after it.
    CALL_HOST_CLOCK.with(|cell| {
        cell.set(CallHostClock::Inside(
            host_clock().filter(|_| game_fullscreen),
        ));
    });
    let hr = call(mode);
    CALL_HOST_CLOCK.with(|cell| cell.set(CallHostClock::Outside));
    // SAFETY: as above.
    unsafe { hook(user, kind, site.device, site.pp9, focus, slot, 1) };
    hr
}

#[cfg(test)]
mod tests;
