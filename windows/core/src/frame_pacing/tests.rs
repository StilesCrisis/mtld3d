//! Naming the host's pacers: once, and each device's pacer made from them.

use super::{DefaultPacer, FramePacer, HostTable, Schedule, create, install};

struct Fixed;

impl FramePacer for Fixed {
    fn schedule(&mut self, tick_ns: u64, _period_ns: u64, _newer: bool, _now_ns: u64) -> Schedule {
        Schedule::At(tick_ns + 1)
    }

    fn report(&mut self, _tick_ns: u64, _shown_ns: u64) {}
}

/// One test, since the pacers are named once per process.
#[test]
fn the_host_names_its_pacers_once_and_each_device_gets_one() {
    let default = Schedule::At(5 + DefaultPacer::HEADROOM_NS);
    assert_eq!(
        create().schedule(5, 0, false, 0),
        default,
        "mtld3d's own before the host names one"
    );
    assert!(install(*HostTable::new(|| Box::new(Fixed))));
    assert_eq!(create().schedule(5, 0, false, 0), Schedule::At(6));
    assert!(
        !install(*HostTable::new(|| Box::new(DefaultPacer))),
        "a second table is refused"
    );
    assert_eq!(
        create().schedule(5, 0, false, 0),
        Schedule::At(6),
        "the first table stays"
    );
}
