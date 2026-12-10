use core::{
    ffi::c_void,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    FramePacer, HostPacerFns, SCHEDULE_AT, SCHEDULE_DROP, SCHEDULE_LATER, Schedule, create, decode,
    install,
};

#[test]
fn decode_names_each_answer() {
    assert_eq!(decode(SCHEDULE_AT, 7, 3), Schedule::At(7));
    assert_eq!(decode(SCHEDULE_DROP, 7, 3), Schedule::Drop);
    assert_eq!(decode(SCHEDULE_LATER, 7, 3), Schedule::Later(7));
}

#[test]
fn an_unknown_answer_shows_the_frame_on_its_tick() {
    assert_eq!(decode(9, 7, 3), Schedule::At(3));
}

/// What the host functions below saw, as one host's state.
struct Seen {
    reports: AtomicU64,
    destroyed: AtomicU64,
}

unsafe extern "C" fn host_create(user: *mut c_void) -> *mut c_void {
    user
}

/// Shows a tick 1000 ns late, drops it when a newer frame waits.
unsafe extern "C" fn host_schedule(
    _pacer: *mut c_void,
    tick_ns: u64,
    newer: bool,
    _now_ns: u64,
    at_ns: *mut u64,
) -> u32 {
    if newer {
        return SCHEDULE_DROP;
    }
    // SAFETY: the library passes a live out-pointer.
    unsafe { at_ns.write(tick_ns + 1000) };
    SCHEDULE_AT
}

unsafe extern "C" fn host_report(pacer: *mut c_void, tick_ns: u64, shown_ns: u64) {
    // SAFETY: `pacer` is the `Seen` the test installed, alive for the process.
    let seen = unsafe { &*pacer.cast::<Seen>() };
    seen.reports
        .fetch_add(shown_ns - tick_ns, Ordering::Relaxed);
}

unsafe extern "C" fn host_destroy(pacer: *mut c_void) {
    // SAFETY: as `host_report`.
    let seen = unsafe { &*pacer.cast::<Seen>() };
    seen.destroyed.fetch_add(1, Ordering::Relaxed);
}

/// The one test that names a host pacer: the hook is the process's, set once.
#[test]
fn a_host_pacer_is_made_per_device_and_freed_with_it() {
    let seen: &'static Seen = Box::leak(Box::new(Seen {
        reports: AtomicU64::new(0),
        destroyed: AtomicU64::new(0),
    }));
    let fns = HostPacerFns {
        create: Some(host_create),
        schedule: Some(host_schedule),
        report: Some(host_report),
        destroy: Some(host_destroy),
        user: core::ptr::from_ref(seen).cast_mut().cast(),
    };
    let missing = HostPacerFns {
        report: None,
        ..fns
    };
    // SAFETY: the functions above keep the contract; `seen` lives for the process.
    let refused = unsafe { install(missing) };
    assert!(!refused, "a pacer missing a function is refused");
    // SAFETY: as above.
    let named = unsafe { install(fns) };
    assert!(named);
    // SAFETY: as above.
    let again = unsafe { install(fns) };
    assert!(!again, "a second pacer leaves the first in place");
    let mut first: Box<dyn FramePacer> = create().expect("the host pacer makes one");
    let second = create().expect("and one for another device");
    assert_eq!(first.schedule(10, false, 5), Schedule::At(1010));
    assert_eq!(first.schedule(10, true, 5), Schedule::Drop);
    first.report(10, 60);
    assert_eq!(seen.reports.load(Ordering::Relaxed), 50);
    drop(first);
    drop(second);
    assert_eq!(seen.destroyed.load(Ordering::Relaxed), 2);
}
