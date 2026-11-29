use super::*;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

#[test]
fn split_align_and_merge_in_both_directions() {
    for fit in [Fit::First, Fit::Best] {
        let mut p = Pool::new(fit, 64, 1, 4).unwrap();
        let parent = p.add_parent().unwrap();
        let a = p.allocate(5, 1).unwrap();
        let b = p.allocate(7, 32).unwrap();
        let c = p.allocate(23, 4).unwrap();
        assert_eq!((a.offset, b.offset, c.offset), (0, 32, 8));
        assert_eq!(p.stats().internal, 5);
        assert_eq!(p.remove_parent(parent), Err(Error::Busy));
        p.free(a.id).unwrap();
        p.free(b.id).unwrap();
        p.verify().unwrap();
        p.free(c.id).unwrap();
        p.verify().unwrap();
        assert_eq!(p.stats().largest, 64);
        assert_eq!(p.stats().external, 0);
        p.remove_parent(parent).unwrap();
        assert_eq!(p.stats(), Stats::default());
    }
}
#[test]
fn fits_choose_different_holes_and_preserve_addresses() {
    for (fit, expected) in [(Fit::First, 0), (Fit::Best, 55)] {
        let mut p = Pool::new(fit, 100, 1, 1).unwrap();
        let wide = p.allocate(50, 1).unwrap();
        let fixed = p.allocate(5, 1).unwrap();
        let small = p.allocate(20, 1).unwrap();
        let tail = p.allocate(25, 1).unwrap();
        p.free(wide.id).unwrap();
        p.free(small.id).unwrap();
        let next = p.allocate(16, 1).unwrap();
        assert_eq!(next.offset, expected);
        assert_eq!(p.active[&fixed.id], fixed);
        assert_eq!(p.active[&tail.id], tail);
        p.verify().unwrap();
    }
}
#[test]
fn zero_overflow_wrong_pool_and_stale_ids_fail_atomically() {
    assert!(matches!(
        Pool::new(Fit::First, u64::MAX, 2, 1),
        Err(Error::Overflow)
    ));
    let mut p = Pool::new(Fit::Best, 64, 1, 8).unwrap();
    let mut q = Pool::new(Fit::Best, 64, 1, 8).unwrap();
    for (size, align, error) in [
        (0, 1, Error::Size),
        (1, 0, Error::Alignment),
        (1, 3, Error::Alignment),
        (u64::MAX, 8, Error::Overflow),
        (65, 1, Error::Capacity),
    ] {
        assert_eq!(p.allocate(size, align), Err(error));
        assert_eq!(p.stats(), Stats::default());
    }
    let a = p.allocate(1, 1u64 << 63).unwrap();
    assert_eq!(q.free(a.id), Err(Error::UnknownAllocation));
    assert_eq!(q.remove_parent(a.parent), Err(Error::UnknownParent));
    p.free(a.id).unwrap();
    let replacement = p.allocate(1, 1).unwrap();
    assert_ne!(replacement.id, a.id);
    assert_eq!(p.free(a.id), Err(Error::UnknownAllocation));
    p.free(replacement.id).unwrap();
    p.remove_parent(a.parent).unwrap();
    assert_ne!(p.add_parent().unwrap(), a.parent);
    p.allocation_seq = u64::MAX;
    let before = p.stats();
    assert_eq!(p.allocate(1, 1), Err(Error::Overflow));
    assert_eq!(p.stats(), before);
    p.verify().unwrap();
}
#[test]
fn full_u64_parent_and_alignment_overflow_skip() {
    let mut p = Pool::new(Fit::First, u64::MAX, 1, 1).unwrap();
    let a = p.allocate(u64::MAX - 1, 1).unwrap();
    assert_eq!(p.allocate(1, 8), Err(Error::Capacity));
    let b = p.allocate(1, 1).unwrap();
    p.verify().unwrap();
    p.free(a.id).unwrap();
    p.free(b.id).unwrap();
    assert_eq!(p.stats().available, u64::MAX);
    p.verify().unwrap();
}
#[test]
fn concurrent_winners_stay_live_and_parent_charge_is_unique() {
    for n in [1usize, 2, 4, 6, 12] {
        let pool = Arc::new(Mutex::new(Pool::new(Fit::First, 1024, 1, 1).unwrap()));
        let gate = Barrier::new(n);
        let results = thread::scope(|scope| {
            let joins: Vec<_> = (0..n)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        pool.lock().unwrap().allocate(256, 256)
                    })
                })
                .collect();
            joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut p = pool.lock().unwrap();
        let wins = n.min(4);
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), wins);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(Error::Capacity)))
                .count(),
            n - wins
        );
        assert_eq!(p.stats().committed, 1024);
        assert_eq!(p.stats().occupied, 256 * wins as u64);
        p.verify().unwrap();
        for r in results.into_iter().flatten() {
            p.free(r.id).unwrap();
        }
        assert_eq!(p.stats().active, 0);
        p.verify().unwrap();
    }
}

#[test]
fn one_hundred_thousand_operations_audited_per_strategy() {
    // Logical lifetimes evolve independently of placement and rejection, including frees.
    for fit in [Fit::First, Fit::Best] {
        let mut p = Pool::new(fit, 4096, 4, 8).unwrap();
        let mut slots = [None; 32];
        let mut seed = 0x85a_cafe_u64;
        let mut payload = 0;
        for _ in 0..100_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let slot = &mut slots[(seed >> 32) as usize % 32];
            if let Some(previous) = slot.take() {
                if let Some(r) = previous {
                    let r: Region = r;
                    p.free(r.id).unwrap();
                    payload -= r.requested;
                }
            } else {
                let size = 1 + (seed >> 16) % 1536;
                let alignment = 1 << ((seed >> 52) % 11);
                match p.allocate(size, alignment) {
                    Ok(r) => {
                        payload += size;
                        *slot = Some(Some(r));
                    }
                    Err(Error::Capacity) => *slot = Some(None),
                    other => panic!("unexpected {other:?}"),
                }
            }
            p.verify().unwrap();
            assert_eq!(p.stats().payload, payload);
        }
        for r in slots.into_iter().flatten().flatten() {
            p.free(r.id).unwrap();
        }
        p.verify().unwrap();
        assert_eq!(p.stats().active, 0);
    }
}
