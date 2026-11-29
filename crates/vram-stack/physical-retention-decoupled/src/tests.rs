use super::*;
use pool_retention_refined::Strategy;
use std::sync::{Barrier, Mutex, mpsc};
use std::time::Duration;

fn engine() -> Engine {
    let mut e = Engine::new(Config {
        strategy: Strategy::Immediate,
        fit: Fit::Best,
        segregate: true,
        warm_floor: false,
        backoff: [1, 2, 4],
        max_parents: 4,
        max_records: 8,
        max_resources: 16,
    })
    .unwrap();
    e.bind_owner(9, 23).unwrap();
    publish(&mut e, 1, 1);
    e
}
fn publish(e: &mut Engine, g: u64, t: u64) {
    e.time(t).unwrap();
    e.snapshot(
        g,
        t,
        Sample {
            budget_mib: 5739,
            usage_mib: 0,
            global_mib: 1000,
            pending_mib: 0,
        },
    )
    .unwrap();
}
fn key() -> Key {
    Key {
        size: 4 * MIB,
        kind: 1,
        heap: 0,
        class: Class::Dynamic,
    }
}
fn fill(e: &mut Engine, id: u64) -> u64 {
    let RequestResult::Allocate(p) = e.request(id, key(), key().size, 256, false).unwrap() else {
        panic!("new parent expected");
    };
    e.allocation(p, Outcome::Confirmed).unwrap();
    p
}
fn batch(e: &mut Engine, r: u64) -> Evidence {
    let k = Evidence {
        owner: 9,
        generation: 23,
        queue: 0,
        batch: r,
        fence: r,
    };
    e.prepare_batch(k, &[r]).unwrap();
    e.sent(k).unwrap();
    k
}

#[test]
fn timeout_or_disconnect_keeps_parent_and_disables_recovery() {
    for closed in [false, true] {
        let mut e = engine();
        let p = fill(&mut e, 1);
        let k = batch(&mut e, 1);
        let (sender, receiver) = mpsc::channel::<Evidence>();
        let mut sender = Some(sender);
        if closed {
            drop(sender.take());
        }
        let err = receiver.recv_timeout(Duration::ZERO).unwrap_err();
        assert_eq!(
            err,
            if closed {
                mpsc::RecvTimeoutError::Disconnected
            } else {
                mpsc::RecvTimeoutError::Timeout
            }
        );
        e.quarantine(p).unwrap();
        assert!(e.observe_completion(k).is_err());
        assert!(e.destroyed(1).is_err());
        assert!(e.maintenance().is_empty());
        assert!(e.request(2, key(), 256, 256, false).is_err());
        assert_eq!(e.stats().committed, 4 * MIB);
        e.verify().unwrap();
    }
}

#[test]
fn active_and_retired_parents_cannot_be_freed_and_debt_waits_for_fresh_capture() {
    let mut e = engine();
    let p = fill(&mut e, 1);
    assert!(e.release(p, Outcome::Confirmed).is_err());
    let k = batch(&mut e, 1);
    assert!(
        e.maintenance().is_empty()
            && e.destroyed(1).is_err()
            && e.release(p, Outcome::Confirmed).is_err()
    );
    e.observe_completion(k).unwrap();
    e.destroyed(1).unwrap();
    assert_eq!(e.maintenance(), vec![p]);
    let margin = e.margin();
    e.release(p, Outcome::Confirmed).unwrap();
    assert_eq!(e.margin(), margin);
    assert!(e.release(p, Outcome::Confirmed).is_err());
    assert_eq!(e.stats().unreconciled, 4 * MIB);
    assert!(
        e.snapshot(
            2,
            1,
            Sample {
                budget_mib: 5739,
                usage_mib: 0,
                global_mib: 1000,
                pending_mib: 0
            }
        )
        .is_err()
    );
    publish(&mut e, 3, 2);
    assert_eq!(e.records_len(), 0);
    assert_eq!(e.stats().unreconciled, 0);
    assert_eq!(
        e.release(p, Outcome::Confirmed),
        Err(pool_retention_refined::Error::Unknown)
    );
}

#[test]
fn reuse_races_with_selection_and_ambiguous_free_never_becomes_credit() {
    for _ in 0..64 {
        let mut e = engine();
        let p = fill(&mut e, 1);
        let k = batch(&mut e, 1);
        e.observe_completion(k).unwrap();
        e.destroyed(1).unwrap();
        let state = Mutex::new(e);
        let barrier = Barrier::new(2);
        std::thread::scope(|s| {
            let task = s.spawn(|| {
                barrier.wait();
                state.lock().unwrap().maintenance()
            });
            barrier.wait();
            let r = state
                .lock()
                .unwrap()
                .request(2, key(), 256, 256, false)
                .unwrap();
            let v = task.join().unwrap();
            if v.is_empty() {
                assert_eq!(r, RequestResult::Placed);
            } else {
                assert_eq!(v, vec![p]);
                let RequestResult::Allocate(new) = r else {
                    panic!("reused evicting")
                };
                assert_ne!(new, p);
                let mut e = state.lock().unwrap();
                e.release(p, Outcome::Ambiguous).unwrap();
                e.allocation(new, Outcome::Rejected).unwrap();
                assert!(e.admission_frozen());
                assert_eq!(e.stats().quarantined, 4 * MIB);
            }
        });
        state.into_inner().unwrap().verify().unwrap();
    }
}

#[test]
fn capture_decode_rejects_partial_duplicate_old_clock_and_thermal_limit() {
    use crate::sampling::decode;
    let base = [5, 2, 100, 110, 1, 5739 * MIB, 0, 0, 49 * MIB, 38, 0];
    assert!(decode(&base, 5, 2, Duration::ZERO).is_ok());
    assert!(decode(&base[..10], 5, 2, Duration::ZERO).is_err());
    assert!(decode(&base, 5, 3, Duration::ZERO).is_err());
    assert!(decode(&base, 6, 2, Duration::ZERO).is_err());
    assert!(decode(&base, 5, 2, Duration::from_millis(501)).is_err());
    for (slot, value) in [
        (3, 99),
        (3, 500000101),
        (4, 0),
        (5, 0),
        (9, 85),
        (10, 257 * MIB),
    ] {
        let mut raw = base;
        raw[slot] = value;
        assert!(decode(&raw, 5, 2, Duration::ZERO).is_err());
    }
}
#[test]
fn receipts_require_release_sequence_identity_and_consumed_fence() {
    use crate::ledger::Ledger;
    let mut l = Ledger::default();
    let id = [10, 11, 12];
    l.ack("PREP", [2, 64, 0, 0, 0], &[2], id).unwrap();
    l.ack("ALLOC", [7, 64, 0, 0, 0], &[7], id).unwrap();
    l.ack("BIND", [2, 7, 0, 0, 0], &[2], id).unwrap();
    l.request("RUN", [1, 2, 0, 0, 0]).unwrap();
    assert!(l.release("FREE", 7, &[7, 10, 11, 12, 1], id).is_err());
    l.ack("RUN", [1, 0, 0, 0, 0], &[10, 11, 0, 1, 1], id)
        .unwrap();
    assert!(l.release("DESTROY", 2, &[2, 10, 11, 12, 1], id).is_err());
    l.ack("WAIT", [1, 0, 0, 0, 0], &[10, 11, 0, 1, 1], id)
        .unwrap();
    assert!(l.release("DESTROY", 2, &[2, 10, 11, 12, 1], id).is_err());
    l.ack("CONSUME", [1, 0, 0, 0, 0], &[10, 11, 0, 1, 1], id)
        .unwrap();
    assert!(l.release("DESTROY", 2, &[2, 10, 12, 12, 1], id).is_err());
    assert!(l.release("DESTROY", 2, &[2, 10, 11, 13, 1], id).is_err());
    l.release("DESTROY", 2, &[2, 10, 11, 12, 1], id).unwrap();
    let clean = [1, 1, 1, 1, 64, 10, 11, 12, 0, 1, 1, 1, 1, 1, 2, 15, 0];
    assert!(l.clean(&clean, id, 15).is_err());
    assert!(l.release("DESTROY", 2, &[2, 10, 11, 12, 1], id).is_err());
    l.release("FREE", 7, &[7, 10, 11, 12, 2], id).unwrap();
    assert!(l.clean(&clean, id, 15).is_err());
    l.captured(1, 0).unwrap();
    assert!(l.clean(&clean[..16], id, 15).is_err());
    assert!(l.clean(&clean, [10, 12, 12], 15).is_err());
    assert!(l.clean(&clean, id, 15).is_ok());
}
