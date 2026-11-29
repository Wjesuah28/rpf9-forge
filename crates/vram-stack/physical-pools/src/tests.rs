use super::*;
use memory_pool::Fit;
use pool_vulkan_adapter::{Class, Config, Placement, Preference};
use std::sync::{Barrier, Mutex};
use std::thread;

fn model() -> Protocol {
    Protocol::new(
        Adapter::new(Config {
            fit: Fit::First,
            parent_size: 64,
            max_parents: 1,
            max_dedicated_bytes: 0,
            max_records: 8,
            queues: 1,
            memory_type: 0,
            heap: 0,
            granularity: 1,
            preference: Preference::UsePool,
        })
        .unwrap(),
        9,
        15,
    )
    .unwrap()
}
fn req(r: u64) -> Requirements {
    Requirements {
        nominal: 32,
        physical: 64,
        alignment: 16,
        memory_type_bits: 1,
        memory_type: 0,
        heap: 0,
        class: Class::Buffer,
        requires_dedicated: false,
        prefers_dedicated: false,
        owner: 9,
        resource: r,
    }
}
fn setup() -> (Protocol, Allocation) {
    let mut p = model();
    let a = p.insert(req(1)).unwrap();
    p.bind(1).unwrap();
    (p, a)
}

#[test]
fn unsubmitted_fabricated_stale_and_mismatched_fences() {
    let (mut p, _) = setup();
    let k = p.prepare(&[1]).unwrap();
    assert!(p.completed(k).is_err());
    p.sent(k).unwrap();
    assert!(p.completed(Key { fence: 2, ..k }).is_err());
    assert!(p.completed(Key { batch: 3, ..k }).is_err());
    assert!(p.completed(Key { owner: 1, ..k }).is_err());
    assert!(
        p.completed(Key {
            generation: 14,
            ..k
        })
        .is_err()
    );
    assert!(p.completed(Key { queue: 1, ..k }).is_err());
    p.retire(1).unwrap();
    assert!(p.may_destroy(1).is_err());
    assert!(p.consumed(k).is_err());
    assert!(p.prepare(&[1]).is_err());
    p.completed(k).unwrap();
    assert!(p.completed(k).is_err());
    p.consumed(k).unwrap();
    p.verify().unwrap();
}

#[test]
fn destruction_precedes_reuse_and_parent_release() {
    use vram_reservations::{Manager, Request, Snapshot};
    let (mut p, a) = setup();
    let Placement::Pool(s) = a.placement else {
        panic!("pool expected")
    };
    let ledger = Manager::new().unwrap();
    ledger
        .publish(
            Snapshot {
                generation: 1,
                captured_at: std::time::Instant::now(),
                budget_bytes: 5739 << 20,
                local_used_bytes: 0,
                global_used_bytes: 0,
            },
            &[],
        )
        .unwrap();
    let charge = ledger.reserve(Request::Essential, 64).unwrap();
    ledger.confirm(charge.id()).unwrap();
    let k = p.prepare(&[1]).unwrap();
    p.retire(1).unwrap();
    p.sent(k).unwrap();
    assert!(p.insert(req(2)).is_err());
    assert!(p.remove_parent(s.parent).is_err());
    assert_eq!(ledger.status().unwrap().confirmed_bytes, 64);
    p.completed(k).unwrap();
    p.consumed(k).unwrap();
    assert!(p.reclaim(1).is_err());
    assert!(p.insert(req(2)).is_err());
    p.destroyed(1).unwrap();
    assert!(p.insert(req(2)).is_err());
    p.reclaim(1).unwrap();
    let Placement::Pool(t) = p.insert(req(2)).unwrap().placement else {
        panic!("pool expected")
    };
    assert_eq!((s.parent, s.offset), (t.parent, t.offset));
    p.retire(2).unwrap();
    p.destroyed(2).unwrap();
    p.reclaim(2).unwrap();
    p.remove_parent(s.parent).unwrap();
    ledger.release(charge.id()).unwrap();
    assert_eq!(ledger.status().unwrap().confirmed_bytes, 0);
    p.verify().unwrap();
}

#[test]
fn timeout_ambiguity_and_backend_loss_hold_memory() {
    for stage in 0..3 {
        let (mut p, a) = setup();
        let Placement::Pool(r) = a.placement else {
            panic!("pool expected")
        };
        let k = p.prepare(&[1]).unwrap();
        if stage > 0 {
            p.sent(k).unwrap();
        }
        p.retire(1).unwrap();
        if stage == 2 {
            p.completed(k).unwrap();
        }
        p.quarantine();
        assert!(p.completed(k).is_err());
        assert!(p.destroyed(1).is_err());
        assert!(p.reclaim(1).is_err());
        assert!(p.remove_parent(r.parent).is_err());
        assert!(p.insert(req(2)).is_err());
        assert_eq!(p.metadata().pooled_bytes, 64);
        p.verify().unwrap();
    }
}

#[test]
fn retirement_races_with_registration_without_exposing_retired_resources() {
    for _ in 0..64 {
        let (p, _) = setup();
        let p = Mutex::new(p);
        let b = Barrier::new(2);
        thread::scope(|s| {
            let t = s.spawn(|| {
                b.wait();
                p.lock().unwrap().prepare(&[1])
            });
            b.wait();
            p.lock().unwrap().retire(1).unwrap();
            let result = t.join().unwrap();
            let mut p = p.lock().unwrap();
            if let Ok(k) = result {
                assert!(p.may_destroy(1).is_err());
                p.sent(k).unwrap();
                p.completed(k).unwrap();
                p.consumed(k).unwrap();
            }
            p.destroyed(1).unwrap();
            p.reclaim(1).unwrap();
            p.verify().unwrap();
        });
    }
}
