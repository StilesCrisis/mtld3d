use super::*;

const fn record(tick_ns: u64, presented_s: f64) -> Shown {
    Shown {
        tick_ns,
        present_at_ns: tick_ns + 1,
        presented_s,
    }
}

/// Records are taken oldest first, no more than the caller has room for, and only once.
#[test]
fn records_are_taken_oldest_first_and_once() {
    let queue = ShownQueue::default();
    let mut out = [Shown::default(); 2];
    queue.note(record(10, 1.5));
    queue.note(record(20, 0.0));
    queue.note(record(30, 2.5));
    assert_eq!(queue.take(&mut out), 2);
    assert_eq!(out, [record(10, 1.5), record(20, 0.0)]);
    assert_eq!(queue.take(&mut out), 1);
    assert_eq!(out[0], record(30, 2.5));
    assert_eq!(queue.take(&mut out), 0, "taken once");
}

/// A queue the host does not drain keeps the newest records.
#[test]
fn past_capacity_the_oldest_records_go() {
    let queue = ShownQueue::default();
    for tick in 0..CAPACITY as u64 + 2 {
        queue.note(record(tick, 0.0));
    }
    let mut all = vec![Shown::default(); CAPACITY + 2];
    assert_eq!(queue.take(&mut all), CAPACITY);
    assert_eq!(all[0].tick_ns, 2, "the two oldest went first");
}
