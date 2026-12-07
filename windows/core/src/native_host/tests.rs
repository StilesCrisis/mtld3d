use core::ffi::c_void;
use std::sync::Mutex;

use mtld3d_types::D3DPRESENT_PARAMETERS;

use super::{PresentParamsCall, PresentParamsSite, around_present_params, set_present_params_hook};

/// One call of the hook, as the hook saw it.
///
/// `*pp` as a `u32`, `kind`, device, focus, whether it had a mode slot, `after`.
type Seen = (u32, i32, usize, usize, bool, i32);

/// What the hook saw, in order.
static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

/// The tests share the process-wide hook, so they take turns.
static TURN: Mutex<()> = Mutex::new(());

/// A hook that records each call; before the call it doubles `*pp` and nulls an Ex call's mode.
unsafe extern "C" fn record(
    _user: *mut c_void,
    kind: i32,
    device: *mut c_void,
    pp: *mut c_void,
    focus: *mut c_void,
    mode: *mut *mut c_void,
    after: i32,
) {
    let pp = pp.cast::<u32>();
    // SAFETY: the tests pass the address of a live `u32`, or of parameters
    // whose first field is one.
    let value = unsafe { pp.read() };
    SEEN.lock().unwrap().push((
        value,
        kind,
        device as usize,
        focus as usize,
        !mode.is_null(),
        after,
    ));
    if after == 0 {
        // SAFETY: as above.
        unsafe { pp.write(value * 2) };
        if !mode.is_null() {
            // SAFETY: a non-null slot is the live local the call gave the hook.
            unsafe { mode.write(core::ptr::null_mut()) };
        }
    }
}

#[test]
fn without_a_hook_the_call_runs_alone_with_the_callers_mode() {
    let _turn = TURN.lock().unwrap();
    let mut pp: u32 = 21;
    let site = PresentParamsSite {
        kind: PresentParamsCall::Reset,
        device: 0x10 as *mut c_void,
        pp9: (&raw mut pp).cast(),
        mode: Some(0x30 as *mut c_void),
    };
    let hr = around_present_params(
        site,
        || unreachable!("no hook, no focus"),
        |mode| {
            assert_eq!(mode as usize, 0x30);
            7
        },
    );
    assert_eq!(hr, 7);
    assert_eq!(pp, 21);
}

#[test]
fn the_hook_runs_around_the_call_and_may_change_the_parameters_and_drop_the_mode() {
    let _turn = TURN.lock().unwrap();
    SEEN.lock().unwrap().clear();
    // Whole parameters, since the call reads `Windowed`; the hook doubles
    // `BackBufferWidth`, their first field.
    let mut pp = D3DPRESENT_PARAMETERS {
        back_buffer_width: 21,
        back_buffer_height: 0,
        back_buffer_format: 0,
        back_buffer_count: 0,
        multi_sample_type: 0,
        multi_sample_quality: 0,
        swap_effect: 0,
        device_window: 0,
        windowed: 1,
        enable_auto_depth_stencil: 0,
        auto_depth_stencil_format: 0,
        flags: 0,
        full_screen_refresh_rate_in_hz: 0,
        presentation_interval: 0,
    };
    let pp_ptr = (&raw mut pp).cast::<c_void>();
    // SAFETY: `record` is callable from any thread for the rest of the test binary.
    unsafe { set_present_params_hook(Some(record), core::ptr::null_mut()) };

    let ex = PresentParamsSite {
        kind: PresentParamsCall::Reset,
        device: 0x10 as *mut c_void,
        pp9: pp_ptr,
        mode: Some(0x30 as *mut c_void),
    };
    let hr = around_present_params(
        ex,
        || 0x40 as *mut c_void,
        |mode| {
            assert!(
                mode.is_null(),
                "the call goes on with the mode the hook left"
            );
            // SAFETY: `pp_ptr` addresses the live `pp`.
            i32::try_from(unsafe { pp_ptr.cast::<u32>().read() }).unwrap()
        },
    );
    assert_eq!(hr, 42, "the call sees what the hook wrote before it");

    let plain = PresentParamsSite {
        kind: PresentParamsCall::CreateDevice,
        device: core::ptr::null_mut(),
        pp9: pp_ptr,
        mode: None,
    };
    let hr = around_present_params(
        plain,
        || 0x50 as *mut c_void,
        |mode| {
            assert!(mode.is_null());
            0
        },
    );
    assert_eq!(hr, 0);

    // SAFETY: removing the hook has no precondition.
    unsafe { set_present_params_hook(None, core::ptr::null_mut()) };
    assert_eq!(
        *SEEN.lock().unwrap(),
        [
            (21, 1, 0x10, 0x40, true, 0),
            (42, 1, 0x10, 0x40, true, 1),
            (42, 0, 0, 0x50, false, 0),
            (84, 0, 0, 0x50, false, 1),
        ]
    );
}

#[test]
fn null_parameters_skip_the_hook() {
    let _turn = TURN.lock().unwrap();
    SEEN.lock().unwrap().clear();
    // SAFETY: as in the test above.
    unsafe { set_present_params_hook(Some(record), core::ptr::null_mut()) };
    let site = PresentParamsSite {
        kind: PresentParamsCall::Reset,
        device: 0x10 as *mut c_void,
        pp9: core::ptr::null_mut(),
        mode: None,
    };
    let hr = around_present_params(site, || unreachable!("no parameters, no focus"), |_| 3);
    // SAFETY: as above.
    unsafe { set_present_params_hook(None, core::ptr::null_mut()) };
    assert_eq!(hr, 3);
    assert!(SEEN.lock().unwrap().is_empty());
}
