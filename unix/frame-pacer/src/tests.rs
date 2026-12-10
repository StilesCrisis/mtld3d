//! The table between a host and the library, from both ends.
//!
//! A host's pacer made through [`HostTable::new`] and called through
//! [`Pacers`], as libd3d9metal calls it: each answer comes back as the host
//! gave it, reports reach the host's pacer, a device's pacer is dropped
//! when the library lets go of it, and a host's `None` leaves a device the
//! default. A table of another layout version is refused.

use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};

use super::{FramePacer, HostTable, Schedule};

/// Answers `schedule` from a script, records reports, and counts itself dropped.
struct Scripted {
    answers: Vec<Schedule>,
    reports: Arc<Mutex<Vec<(u64, u64)>>>,
    dropped: Arc<AtomicUsize>,
}

impl FramePacer for Scripted {
    fn schedule(&mut self, _tick_ns: u64, _newer: bool, _now_ns: u64) -> Schedule {
        self.answers.remove(0)
    }

    fn report(&mut self, tick_ns: u64, shown_ns: u64) {
        self.reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((tick_ns, shown_ns));
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn a_hosts_pacer_answers_and_hears_reports_through_the_table() {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (made_reports, made_dropped) = (Arc::clone(&reports), Arc::clone(&dropped));
    let table = HostTable::new(move || {
        Some(Box::new(Scripted {
            answers: vec![Schedule::At(7), Schedule::Drop, Schedule::Later(9)],
            reports: Arc::clone(&made_reports),
            dropped: Arc::clone(&made_dropped),
        }) as Box<dyn FramePacer>)
    });
    let pacers = table.pacers().expect("a table of this layout");
    let mut pacer = pacers.make().expect("the host gives a pacer");
    assert_eq!(pacer.schedule(1, false, 2), Schedule::At(7));
    assert_eq!(pacer.schedule(1, true, 3), Schedule::Drop);
    assert_eq!(pacer.schedule(4, false, 5), Schedule::Later(9));
    pacer.report(1, 8);
    assert_eq!(
        *reports.lock().unwrap_or_else(PoisonError::into_inner),
        [(1, 8)]
    );
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
    drop(pacer);
    assert_eq!(
        dropped.load(Ordering::Relaxed),
        1,
        "the host's pacer is dropped"
    );
}

#[test]
fn a_host_that_gives_no_pacer_leaves_the_default() {
    let table = HostTable::new(|| None);
    let pacers = table.pacers().expect("a table of this layout");
    assert!(pacers.make().is_none());
}

#[test]
fn each_device_gets_its_own_pacer() {
    let made = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&made);
    let table = HostTable::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
        Some(Box::new(Scripted {
            answers: Vec::new(),
            reports: Arc::default(),
            dropped: Arc::default(),
        }) as Box<dyn FramePacer>)
    });
    let pacers = table.pacers().expect("a table of this layout");
    let first = pacers.make();
    let second = pacers.make();
    assert!(first.is_some() && second.is_some());
    assert_eq!(made.load(Ordering::Relaxed), 2);
}

#[test]
fn a_table_of_another_layout_is_refused() {
    let mut table = *HostTable::new(|| None);
    table.abi += 1;
    assert!(table.pacers().is_none());
}
