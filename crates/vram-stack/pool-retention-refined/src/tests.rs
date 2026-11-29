use super::*;
use std::sync::{Barrier, Mutex};
use std::thread;

fn config(strategy: Strategy) -> Config {
    Config {
        strategy,
        fit: Fit::Best,
        segregate: true,
        warm_floor: false,
        backoff: [1, 2, 4],
        max_parents: 32,
        max_records: 64,
        max_resources: 64,
    }
}
fn sample(global: u64) -> Sample {
    Sample {
        budget_mib: 5739,
        global_mib: global,
        usage_mib: 0,
        pending_mib: 0,
    }
}
fn key() -> Key {
    Key {
        size: 4 * MIB,
        kind: 1,
        heap: 0,
        class: Class::Dynamic,
    }
}
fn feed(e: &mut Engine, t: u64, g: u64, global: u64) {
    e.time(t).unwrap();
    e.snapshot(g, t, sample(global)).unwrap();
}
fn normal(strategy: Strategy) -> Engine {
    let mut e = Engine::new(config(strategy)).unwrap();
    for g in 1..=6 {
        feed(&mut e, (g - 1) * 250, g, 1000);
    }
    assert_eq!(e.pressure(), Pressure::Normal);
    e
}
fn new_parent(e: &mut Engine, r: u64, k: Key) -> u64 {
    let RequestResult::Allocate(p) = e.request(r, k, k.size, 256, false).unwrap() else {
        panic!("expected new parent");
    };
    e.allocation(p, Outcome::Confirmed).unwrap();
    p
}

#[test]
fn separate_accounting_and_reconciliation_after_release() {
    let mut e = normal(Strategy::Immediate);
    let RequestResult::Allocate(p) = e.request(1, key(), 257, 256, false).unwrap() else {
        panic!("new parent");
    };
    assert_eq!((e.stats().pending, e.stats().committed), (4 * MIB, 0));
    assert!(e.retire(1, 1).is_err());
    e.allocation(p, Outcome::Confirmed).unwrap();
    let s = e.stats();
    assert_eq!(
        (s.committed, s.occupied, s.payload, s.padding, s.free),
        (4 * MIB, 512, 257, 255, 4 * MIB - 512)
    );
    e.retire(1, 1).unwrap();
    assert_eq!(e.stats().retired, 512);
    assert_eq!(e.destroyed(1), Err(Error::Unsafe));
    assert!(e.maintenance().is_empty());
    e.complete(1).unwrap();
    e.destroyed(1).unwrap();
    assert_eq!(e.maintenance(), vec![p]);
    assert_eq!(e.stats().evicting, 4 * MIB);
    assert_eq!(e.stats().committed, 4 * MIB);
    let margin = e.margin();
    e.release(p, Outcome::Confirmed).unwrap();
    assert_eq!((e.stats().committed, e.stats().unreconciled), (0, 4 * MIB));
    assert_eq!(e.margin(), margin);
    e.time(1260).unwrap();
    e.snapshot(7, 1250, sample(1000)).unwrap_err(); // repeated timestamp
    feed(&mut e, 1261, 8, 1000);
    assert_eq!(e.stats().unreconciled, 0);
    assert_eq!(e.margin().unwrap(), margin.unwrap() + 4 * MIB);
    e.verify().unwrap();
}
#[test]
fn old_and_invalid_snapshots_never_expand_admission() {
    let mut e = normal(Strategy::Adaptive);
    assert_eq!(e.snapshot(6, 1250, sample(0)), Err(Error::Order));
    assert_eq!(e.snapshot(99, 1249, sample(0)), Err(Error::Order));
    e.time(1751).unwrap();
    assert_eq!(e.margin(), None);
    assert_eq!(e.quota(), 0);
    assert_eq!(e.request(1, key(), 256, 256, false), Err(Error::Stale));
    assert_eq!(
        e.snapshot(
            7,
            1751,
            Sample {
                budget_mib: 0,
                ..sample(0)
            }
        ),
        Err(Error::Stale)
    );
    assert_eq!(e.quota(), 0);
    feed(&mut e, 1752, 8, 1000);
    assert_eq!(e.pressure(), Pressure::Critical);
    e.verify().unwrap();
}
#[test]
fn class_pressure_limits_and_amortized_volume_pruning() {
    let mut e = normal(Strategy::Adaptive);
    let large = Key {
        size: 64 * MIB,
        ..key()
    };
    let ids: Vec<_> = (1..=3).map(|i| new_parent(&mut e, i, large)).collect();
    for i in 1..=3 {
        e.retire(i, 1).unwrap();
    }
    e.complete(1).unwrap();
    for i in 1..=3 {
        e.destroyed(i).unwrap();
    }
    feed(&mut e, 3250, 7, 1000);
    // A gap resets recovery. Six good samples restore Normal without ticking.
    for g in 8..=12 {
        feed(&mut e, 3250 + (g - 7) * 250, g, 1000);
    }
    assert_eq!(e.pressure(), Pressure::Normal);
    assert_eq!(e.maintenance().len(), 1);
    assert_eq!(e.stats().evicting, 64 * MIB);
    assert_eq!(e.stats().committed, 192 * MIB);
    assert!(e.maintenance().is_empty());
    feed(&mut e, 4750, 13, 4020);
    assert_eq!(e.pressure(), Pressure::Elevated);
    assert_eq!(e.quota(), (588 * MIB * 8 / 100).min(48 * MIB));
    let selected = e.maintenance();
    assert_eq!(selected.len(), 2);
    assert!(selected.iter().all(|id| ids.contains(id)));
    assert_eq!(e.stats().committed, 192 * MIB);
    e.verify().unwrap();
}
#[test]
fn dedicated_quarantine_and_frozen_admission() {
    let mut e = normal(Strategy::Adaptive);
    let RequestResult::Allocate(id) = e.request(1, key(), 17, 1, true).unwrap() else {
        panic!()
    };
    e.allocation(id, Outcome::Confirmed).unwrap();
    assert_eq!(e.stats().dedicated, 17);
    e.retire(1, 1).unwrap();
    e.complete(1).unwrap();
    e.destroyed(1).unwrap();
    assert_eq!(e.maintenance(), vec![id]);
    e.release(id, Outcome::Ambiguous).unwrap();
    assert_eq!((e.stats().quarantined, e.stats().committed), (17, 17));
    assert_eq!(e.request(2, key(), 256, 256, false), Err(Error::Frozen));
    assert!(e.maintenance().is_empty());
    e.verify().unwrap();
}
#[test]
fn heat_is_a_function_of_elapsed_time_and_backoff_is_capped() {
    let mut e = normal(Strategy::Adaptive);
    let h = e.history.entry(key()).or_default();
    for _ in 0..15 {
        h.touch(1250);
    }
    assert_eq!(e.timers(key()).0, 30_000);
    let heat = e.history[&key()].heat(11250);
    for _ in 0..100 {
        let _ = e.maintenance();
    }
    assert_eq!(e.history[&key()].heat(11250), heat);
    assert!(heat < 384);
}
#[test]
fn reuse_and_eviction_mark_share_the_same_lock() {
    for round in 0..64 {
        let mut e = normal(Strategy::Immediate);
        let id = new_parent(&mut e, 1, key());
        e.retire(1, 1).unwrap();
        e.complete(1).unwrap();
        e.destroyed(1).unwrap();
        let b = Barrier::new(2);
        let e = Mutex::new(e);
        thread::scope(|scope| {
            let selector = scope.spawn(|| {
                b.wait();
                e.lock().unwrap().maintenance()
            });
            b.wait();
            let reuse = e
                .lock()
                .unwrap()
                .request(2, key(), 256, 256, false)
                .unwrap();
            let victims = selector.join().unwrap();
            if victims.is_empty() {
                assert_eq!(reuse, RequestResult::Placed);
            } else {
                assert_eq!(victims, vec![id]);
                let RequestResult::Allocate(other) = reuse else {
                    panic!("reused evicting parent")
                };
                assert_ne!(other, id);
                // Simulated backend computes its receipt outside the lock.
                let outcome = if round % 2 == 0 {
                    Outcome::Confirmed
                } else {
                    Outcome::Ambiguous
                };
                let mut e = e.lock().unwrap();
                e.release(id, outcome).unwrap();
                e.allocation(other, Outcome::Rejected).unwrap();
                let expected = if round % 2 == 0 {
                    State::Released
                } else {
                    State::Quarantined
                };
                assert_eq!(e.state(id), Some(expected));
            }
        });
        e.into_inner().unwrap().verify().unwrap();
    }
}
#[test]
fn r001_cpu_predicate_regression() {
    fn historical(id: u64, in_use: u64, fence: bool) -> bool {
        (id == 0 && fence) || id == in_use
    }
    fn corrected(id: u64, in_use: u64, fence: bool) -> bool {
        (id == 0 && fence) || (id != 0 && id == in_use)
    }
    assert!(historical(0, 0, false));
    assert!(!corrected(0, 0, false));
    assert!(corrected(0, 7, true));
    assert!(corrected(7, 7, false));
    assert!(!corrected(8, 7, true));
}
#[test]
fn evidence_rejects_unsent_foreign_forged_out_of_order_and_duplicate() {
    let mut e = normal(Strategy::WorkingSet);
    e.bind_owner(9, 11).unwrap();
    new_parent(&mut e, 1, key());
    new_parent(&mut e, 2, key());
    let a = Evidence {
        owner: 9,
        generation: 11,
        queue: 0,
        batch: 1,
        fence: 1,
    };
    let b = Evidence {
        batch: 2,
        fence: 2,
        ..a
    };
    assert_eq!(e.observe_completion(a), Err(Error::Order));
    assert_eq!(e.prepare_batch(a, &[999]), Err(Error::Unknown));
    e.prepare_batch(a, &[1]).unwrap();
    assert_eq!(e.observe_completion(a), Err(Error::Order));
    e.sent(a).unwrap();
    e.prepare_batch(b, &[2]).unwrap();
    e.sent(b).unwrap();
    for bad in [
        b,
        Evidence { fence: 999, ..a },
        Evidence {
            generation: 10,
            ..a
        },
        Evidence { owner: 4, ..a },
        Evidence {
            batch: 42,
            fence: 42,
            ..a
        },
        Evidence { queue: 1, ..a },
    ] {
        assert_eq!(e.observe_completion(bad), Err(Error::Order));
    }
    assert_eq!(e.destroyed(1), Err(Error::Unsafe));
    e.observe_completion(a).unwrap();
    assert_eq!(e.observe_completion(a), Err(Error::Order));
    assert_eq!(e.destroyed(2), Err(Error::Unsafe));
    e.destroyed(1).unwrap();
    e.observe_completion(b).unwrap();
    e.destroyed(2).unwrap();
    e.verify().unwrap();
}

#[test]
fn hundred_thousand_cycles_bound_records_without_early_credit() {
    use std::time::Instant;
    fn rss() -> Option<u64> {
        std::fs::read_to_string("/proc/self/smaps_rollup")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("Rss:"))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    }
    let mut e = Engine::new(Config {
        max_parents: 2,
        max_records: 2,
        ..config(Strategy::Immediate)
    })
    .unwrap();
    let baseline = rss();
    let mut high = baseline;
    let mut durations = Vec::with_capacity(100_000);
    let mut last_id = 0;
    for n in 1..=100_000 {
        let begin = Instant::now();
        let now = n * 4;
        feed(&mut e, now, n * 2, 1000);
        let before = e.margin().unwrap();
        let id = new_parent(&mut e, n, key());
        assert!(id > last_id);
        last_id = id;
        e.retire(n, n).unwrap();
        assert_eq!(e.destroyed(n), Err(Error::Unsafe));
        e.complete(n).unwrap();
        e.destroyed(n).unwrap();
        assert_eq!(e.maintenance(), vec![id]);
        let after = e.margin().unwrap();
        assert_eq!(after, before - 4 * MIB);
        e.release(id, Outcome::Confirmed).unwrap();
        assert_eq!(e.records_len(), 1);
        assert_eq!(e.stats().unreconciled, 4 * MIB);
        assert_eq!(e.margin().unwrap(), after);
        assert_eq!(e.release(id, Outcome::Confirmed), Err(Error::Unsafe));
        feed(&mut e, now + 1, n * 2 + 1, 1000);
        assert_eq!(e.records_len(), 0);
        assert_eq!(e.stats().unreconciled, 0);
        assert_eq!(e.margin().unwrap(), before);
        assert_eq!(e.release(id, Outcome::Confirmed), Err(Error::Unknown));
        assert_eq!(e.allocation(id, Outcome::Confirmed), Err(Error::Unknown));
        e.verify().unwrap();
        durations.push(begin.elapsed().as_nanos());
        if n % 1000 == 0 {
            high = high.max(rss());
        }
    }
    durations.sort_unstable();
    let p = |n: usize| durations[durations.len() * n / 100 - 1];
    assert_eq!(
        (e.counts().alloc, e.counts().free, e.counts().purged),
        (100_000, 100_000, 100_000)
    );
    assert_eq!(e.counts().records_peak, 1);
    assert_eq!(e.diagnostics_len(), 64);
    assert_eq!(e.stats().committed, 0);
    println!(
        "cycles=100000 parent_record_peak=1 diagnostic_history=64 purged=100000 rss_before_kib={baseline:?} rss_sample_max_kib={high:?} cpu_ns_p50={} p95={} p99={} max={}",
        p(50),
        p(95),
        p(99),
        p(100)
    );
}

#[test]
fn record_cap_blocks_when_terminal_debt_has_not_been_reconciled() {
    let mut e = Engine::new(Config {
        max_parents: 1,
        max_records: 1,
        ..config(Strategy::Immediate)
    })
    .unwrap();
    feed(&mut e, 10, 1, 1000);
    let p = new_parent(&mut e, 1, key());
    e.retire(1, 1).unwrap();
    e.complete(1).unwrap();
    e.destroyed(1).unwrap();
    assert_eq!(e.maintenance(), vec![p]);
    e.release(p, Outcome::Confirmed).unwrap();
    let margin = e.margin();
    assert_eq!(e.request(2, key(), 256, 256, false), Err(Error::Capacity));
    assert_eq!(e.snapshot(2, 10, sample(1000)), Err(Error::Order));
    assert_eq!(e.margin(), margin);
    feed(&mut e, 11, 3, 1000);
    assert!(new_parent(&mut e, 3, key()) > p);
    e.next_parent = u64::MAX;
    e.verify().unwrap();
}
#[test]
fn essential_pressure_logs_reason_without_creating_credit_and_id_overflow_is_checked() {
    let mut e = normal(Strategy::WorkingSet);
    let id = new_parent(&mut e, 1, key());
    e.retire(1, 1).unwrap();
    e.complete(1).unwrap();
    e.destroyed(1).unwrap();
    feed(&mut e, 1500, 7, 4795);
    assert_eq!(
        e.request(
            2,
            Key {
                class: Class::Transient,
                ..key()
            },
            4 * MIB,
            256,
            false
        ),
        Err(Error::Capacity)
    );
    assert_eq!(e.maintenance(), vec![id]);
    assert!(
        e.decision(id)
            .unwrap()
            .applicable
            .contains("ESSENTIAL_ADMISSION")
    );
    let snapshot = e.margin();
    e.release(id, Outcome::Confirmed).unwrap();
    assert_eq!(e.margin(), snapshot);
    feed(&mut e, 1501, 8, 4795);
    e.next_parent = u64::MAX;
    assert_eq!(e.request(3, key(), 256, 256, false), Err(Error::Overflow));
    assert_eq!(e.records_len(), 0);
    e.verify().unwrap();
}
