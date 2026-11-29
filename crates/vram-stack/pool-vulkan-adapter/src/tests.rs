use super::*;
use std::sync::{Barrier, Mutex, mpsc};
use std::thread;

fn config() -> Config {
    Config {
        fit: Fit::First,
        parent_size: 256,
        max_parents: 1,
        max_dedicated_bytes: 512,
        max_records: 16,
        queues: 2,
        memory_type: 3,
        heap: 1,
        granularity: 64,
        preference: Preference::UseDedicated,
    }
}
fn req(resource: u64) -> Requirements {
    Requirements {
        nominal: 7,
        physical: 64,
        alignment: 64,
        memory_type_bits: 8,
        memory_type: 3,
        heap: 1,
        class: Class::Buffer,
        requires_dedicated: false,
        prefers_dedicated: false,
        owner: 9,
        resource,
    }
}
fn span(a: Allocation) -> Region {
    match a.placement {
        Placement::Pool(s) => s,
        _ => panic!("pool expected"),
    }
}
#[test]
fn requirements_preserve_physical_size_alignment_and_memory_type() {
    let mut a = Adapter::new(config()).unwrap();
    let first = span(
        a.allocate(Requirements {
            physical: 7,
            alignment: 1,
            ..req(1)
        })
        .unwrap(),
    );
    let second = span(a.allocate(req(2)).unwrap());
    assert_eq!((first.offset, second.offset, second.occupied), (0, 64, 64));
    for (r, err) in [
        (
            Requirements {
                memory_type_bits: 4,
                ..req(3)
            },
            Error::Incompatible,
        ),
        (
            Requirements {
                memory_type: 32,
                ..req(3)
            },
            Error::Invalid,
        ),
        (Requirements { heap: 0, ..req(3) }, Error::Incompatible),
        (
            Requirements {
                nominal: 0,
                ..req(3)
            },
            Error::Invalid,
        ),
        (
            Requirements {
                physical: 6,
                ..req(3)
            },
            Error::Invalid,
        ),
        (
            Requirements {
                alignment: 3,
                ..req(3)
            },
            Error::Invalid,
        ),
        (
            Requirements {
                class: Class::OptimalImage,
                ..req(3)
            },
            Error::UnsupportedClass,
        ),
        (
            Requirements {
                class: Class::LinearImage,
                ..req(3)
            },
            Error::UnsupportedClass,
        ),
        (req(1), Error::DuplicateResource),
    ] {
        assert_eq!(a.allocate(r), Err(err));
        a.verify().unwrap();
    }
    assert_eq!(a.metadata().free_intervals, 2);
}
#[test]
fn dedicated_route_policy_and_overflow() {
    let mut cfg = config();
    cfg.max_parents = 2;
    cfg.parent_size = u64::MAX;
    assert!(matches!(Adapter::new(cfg), Err(Error::Overflow)));
    let mut cfg = config();
    cfg.preference = Preference::UsePool;
    let mut a = Adapter::new(cfg).unwrap();
    let d = a
        .allocate(Requirements {
            requires_dedicated: true,
            ..req(1)
        })
        .unwrap();
    assert_eq!(d.placement, Placement::Dedicated { bytes: 64 });
    assert_eq!(
        a.allocate(Requirements {
            physical: u64::MAX,
            requires_dedicated: true,
            ..req(2)
        }),
        Err(Error::Overflow)
    );
    assert_eq!(
        a.allocate(Requirements {
            physical: 513,
            requires_dedicated: true,
            ..req(2)
        }),
        Err(Error::Limit)
    );
    span(
        a.allocate(Requirements {
            prefers_dedicated: true,
            ..req(2)
        })
        .unwrap(),
    );
    let q = a.queue(0).unwrap();
    a.submit(q, 1, &[(d.id, 9)]).unwrap();
    a.retire(d.id, 9).unwrap();
    assert_eq!(a.metadata().dedicated_bytes, 64);
    a.complete(q, 1).unwrap();
    a.reclaim(d.id, 9).unwrap();
    assert_eq!(a.metadata().dedicated_bytes, 0);
    a.verify().unwrap();
    let mut a = Adapter::new(config()).unwrap();
    assert_eq!(
        a.allocate(Requirements {
            prefers_dedicated: true,
            ..req(1)
        })
        .unwrap()
        .placement,
        Placement::Dedicated { bytes: 64 }
    );
    assert_eq!(a.metadata().parents, 0);
    a.verify().unwrap();
}
#[test]
fn multiple_queues_and_no_early_reuse() {
    let mut a = Adapter::new(config()).unwrap();
    let x = a
        .allocate(Requirements {
            physical: 256,
            ..req(1)
        })
        .unwrap();
    let b = span(x).parent;
    let q = a.queue(0).unwrap();
    let r = a.queue(1).unwrap();
    a.submit(q, 100, &[(x.id, 9)]).unwrap();
    a.submit(r, 2, &[(x.id, 9)]).unwrap();
    a.retire(x.id, 9).unwrap();
    assert_eq!(a.state(x.id), Ok(Life::Retired));
    assert_eq!(a.submit(q, 101, &[(x.id, 9)]), Err(Error::WrongState));
    assert_eq!(
        a.remove_parent(b),
        Err(Error::Pool(memory_pool::Error::Busy))
    );
    assert_eq!(
        a.allocate(req(2)),
        Err(Error::Pool(memory_pool::Error::Capacity))
    );
    a.complete(q, 100).unwrap();
    a.complete(r, 1).unwrap();
    assert_eq!(a.reclaim(x.id, 9), Err(Error::WrongState));
    a.complete(r, 2).unwrap();
    assert_eq!(a.state(x.id), Ok(Life::Reclaimable));
    assert_eq!(
        a.allocate(req(2)),
        Err(Error::Pool(memory_pool::Error::Capacity))
    );
    a.reclaim(x.id, 9).unwrap();
    assert_eq!(a.reclaim(x.id, 9), Err(Error::WrongState));
    a.verify().unwrap();
    assert_eq!(span(a.allocate(req(2)).unwrap()).offset, 0);
    a.verify().unwrap();
}
#[test]
fn completion_and_ids_are_validated() {
    let mut a = Adapter::new(config()).unwrap();
    let mut b = Adapter::new(config()).unwrap();
    let x = a.allocate(req(1)).unwrap();
    let q = a.queue(0).unwrap();
    assert_eq!(b.complete(q, 1), Err(Error::WrongGeneration));
    assert_eq!(b.retire(x.id, 9), Err(Error::WrongGeneration));
    assert_eq!(a.queue(2), Err(Error::Unknown));
    assert_eq!(a.retire(x.id, 7), Err(Error::WrongOwner));
    assert_eq!(a.submit(q, 4, &[(x.id, 7)]), Err(Error::WrongOwner));
    assert_eq!(a.complete(q, 1), Err(Error::BeyondSubmitted));
    a.submit(q, 4, &[(x.id, 9)]).unwrap();
    assert_eq!(a.submit(q, 4, &[(x.id, 9)]), Err(Error::DuplicateValue));
    assert_eq!(a.submit(q, 3, &[(x.id, 9)]), Err(Error::OutOfOrder));
    a.complete(q, 3).unwrap();
    assert_eq!(a.complete(q, 3), Err(Error::DuplicateValue));
    assert_eq!(a.complete(q, 2), Err(Error::OutOfOrder));
    a.verify().unwrap();
}
#[test]
fn ambiguous_resource_and_lost_queue_stay_charged() {
    let mut a = Adapter::new(config()).unwrap();
    let x = a.allocate(req(1)).unwrap();
    let y = a.allocate(req(2)).unwrap();
    let q = a.queue(0).unwrap();
    a.retire(x.id, 9).unwrap();
    assert_eq!(a.state(x.id), Ok(Life::Reclaimable));
    a.mark_uncertain(x.id, 9).unwrap();
    a.submit(q, 1, &[(y.id, 9)]).unwrap();
    a.lose_queue(q).unwrap();
    a.retire(y.id, 9).unwrap();
    assert_eq!(a.complete(q, 1), Err(Error::Uncertain));
    assert_eq!(a.metadata().uncertain, 2);
    for id in [x.id, y.id] {
        assert_eq!(a.reclaim(id, 9), Err(Error::Uncertain));
    }
    assert_eq!(
        a.remove_parent(span(x).parent),
        Err(Error::Pool(memory_pool::Error::Busy))
    );
    a.verify().unwrap();
}
#[test]
fn terminal_slots_are_bounded_and_ids_never_reused() {
    let mut a = Adapter::new(Config {
        max_records: 1,
        ..config()
    })
    .unwrap();
    let x = a.allocate(req(1)).unwrap();
    assert_eq!(a.forget(x.id, 9), Err(Error::WrongState));
    a.retire(x.id, 9).unwrap();
    a.reclaim(x.id, 9).unwrap();
    assert_eq!(a.metadata().terminal, 1);
    assert_eq!(a.allocate(req(2)), Err(Error::Limit));
    a.remove_parent(span(x).parent).unwrap();
    a.forget(x.id, 9).unwrap();
    assert_eq!(a.state(x.id), Err(Error::Unknown));
    assert_ne!(a.allocate(req(1)).unwrap().id, x.id);
    a.serial = u64::MAX;
    a.verify().unwrap();
}
#[test]
fn backend_wait_runs_outside_lock_and_worker_exit_does_not_release() {
    let a = Mutex::new(Adapter::new(config()).unwrap());
    let x = a
        .lock()
        .unwrap()
        .allocate(Requirements {
            physical: 256,
            ..req(1)
        })
        .unwrap();
    let q = a.lock().unwrap().queue(0).unwrap();
    let (started, ready) = mpsc::channel();
    let (finish, signal) = mpsc::channel();
    thread::scope(|scope| {
        let adapter = &a;
        let worker = scope.spawn(move || {
            adapter.lock().unwrap().submit(q, 1, &[(x.id, 9)]).unwrap();
            started.send(()).unwrap();
            Err::<(), _>("worker failed after dispatch")
        });
        let backend = scope.spawn(move || {
            signal.recv().unwrap();
            adapter.lock().unwrap().complete(q, 1).unwrap();
        });
        ready.recv().unwrap();
        assert!(worker.join().unwrap().is_err());
        {
            let mut a = a.lock().unwrap();
            a.retire(x.id, 9).unwrap();
            assert_eq!(
                a.allocate(req(2)),
                Err(Error::Pool(memory_pool::Error::Capacity))
            );
        }
        finish.send(()).unwrap();
        backend.join().unwrap();
    });
    let mut a = a.into_inner().unwrap();
    a.reclaim(x.id, 9).unwrap();
    a.verify().unwrap();
}
#[test]
fn concurrent_retire_complete_reclaim_and_allocate_preserve_partition() {
    for _ in 0..96 {
        let mut a = Adapter::new(config()).unwrap();
        let x = a
            .allocate(Requirements {
                physical: 256,
                ..req(1)
            })
            .unwrap();
        let q = a.queue(0).unwrap();
        a.submit(q, 1, &[(x.id, 9)]).unwrap();
        let a = Mutex::new(a);
        let gate = Barrier::new(4);
        thread::scope(|scope| {
            scope.spawn(|| {
                gate.wait();
                a.lock().unwrap().retire(x.id, 9).unwrap();
            });
            scope.spawn(|| {
                gate.wait();
                a.lock().unwrap().complete(q, 1).unwrap();
            });
            scope.spawn(|| {
                gate.wait();
                let result = a.lock().unwrap().reclaim(x.id, 9);
                assert!(matches!(result, Ok(()) | Err(Error::WrongState)));
            });
            gate.wait();
            let mut a = a.lock().unwrap();
            let result = a.allocate(req(2));
            assert_eq!(result.is_ok(), a.state(x.id) == Ok(Life::Released));
            a.verify().unwrap();
        });
        let mut a = a.into_inner().unwrap();
        if a.state(x.id) == Ok(Life::Reclaimable) {
            a.reclaim(x.id, 9).unwrap();
        }
        a.verify().unwrap();
    }
}
#[test]
fn fragmented_reclamation_updates_exact_free_interval_count() {
    let mut a = Adapter::new(config()).unwrap();
    let mut live = [None; 12];
    let mut seed = 45u64;
    for step in 0..2048u64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let slot = (seed >> 32) as usize % live.len();
        if let Some(id) = live[slot].take() {
            a.retire(id, 9).unwrap();
            a.verify().unwrap();
            a.reclaim(id, 9).unwrap();
            a.forget(id, 9).unwrap();
        } else {
            let result = a.allocate(Requirements {
                physical: 7 + (seed >> 56) % 35,
                alignment: 1 << ((seed >> 48) % 6),
                ..req(step + 1)
            });
            match result {
                Ok(handle) => live[slot] = Some(handle.id),
                Err(Error::Pool(memory_pool::Error::Capacity)) => {}
                other => panic!("unexpected result: {other:?}"),
            }
        }
        a.verify().unwrap();
    }
    for id in live.into_iter().flatten() {
        a.retire(id, 9).unwrap();
        a.reclaim(id, 9).unwrap();
    }
    a.verify().unwrap();
    assert_eq!(a.metadata().free_intervals, 1);
}
