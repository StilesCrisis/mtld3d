//! Naming the host's pacers: once, and each device's pacer made from them.

use super::{FramePacer, HostTable, Schedule, create, install};

struct Fixed;

impl FramePacer for Fixed {
    fn schedule(&mut self, tick_ns: u64, _newer: bool, _now_ns: u64) -> Schedule {
        Schedule::At(tick_ns + 1)
    }

    fn report(&mut self, _tick_ns: u64, _shown_ns: u64) {}
}

/// One test, since the pacers are named once per process.
#[test]
fn the_host_names_its_pacers_once_and_each_device_gets_one() {
    assert!(create().is_none(), "no pacer before the host names one");
    assert!(install(*HostTable::new(|| {
        Some(Box::new(Fixed) as Box<dyn FramePacer>)
    })));
    let mut pacer = create().expect("a device's pacer");
    assert_eq!(pacer.schedule(5, false, 0), Schedule::At(6));
    assert!(
        !install(*HostTable::new(|| None)),
        "a second table is refused"
    );
    assert!(create().is_some(), "the first table stays");
}
