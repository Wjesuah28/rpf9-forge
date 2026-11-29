use super::*;
use std::sync::Barrier;
use std::thread;

const CHUNK: u64 = 256 * MIB;

fn snapshot(generation: u64, at: Instant, margin: u64) -> Snapshot {
    Snapshot {
        generation,
        captured_at: at,
        budget_bytes: 5739 * MIB,
        local_used_bytes: 0,
        global_used_bytes: (4800 - margin) * MIB,
    }
}
fn manager() -> Manager {
    Manager::with_ttl(Duration::from_secs(60)).unwrap()
}
fn base_time() -> Instant {
    Instant::now() - Duration::from_secs(1)
}
fn tick(t: Instant, generation: u64) -> Instant {
    t + Duration::from_micros(generation)
}
fn feed(m: &Manager, t: Instant, g: u64, margin: u64) {
    m.publish(snapshot(g, tick(t, g), margin), &[]).unwrap();
    audit(m);
}
fn denied(result: Result<Pending, Error>, expected: Error) {
    assert_eq!(result.unwrap_err(), expected);
}

// Independent reconstruction from individual records while holding one consistent lock.
// Also works after a deliberately poisoned mutex; production never bypasses poison.
fn audit(m: &Manager) {
    let l = m.0.lock().unwrap_or_else(|p| p.into_inner());
    let mut pending = 0u128;
    let mut confirmed = 0u128;
    let mut credited = 0u128;
    for (id, e) in &l.entries {
        assert_eq!(id.manager, l.manager);
        assert!((1..=l.last_id).contains(&id.serial));
        assert!(e.bytes > 0);
        match e.phase {
            Phase::Pending => pending += u128::from(e.bytes),
            Phase::Confirmed => confirmed += u128::from(e.bytes),
            _ => {}
        }
        assert_eq!(
            e.confirmed_at.is_some(),
            matches!(e.phase, Phase::Confirmed | Phase::Released)
        );
    }
    for id in &l.credits {
        let entry = &l.entries[id];
        assert_eq!(entry.phase, Phase::Confirmed);
        credited += u128::from(entry.bytes);
    }
    assert_eq!(
        (pending, confirmed, credited),
        (
            u128::from(l.pending),
            u128::from(l.confirmed),
            u128::from(l.credited)
        )
    );
    assert!(credited <= confirmed);
    let charge = pending + confirmed - credited;
    assert_eq!(charge, u128::from(l.charge()));
    if let Ok(obs) = l.observation {
        let s = obs.sampled;
        let local = (s.budget_bytes / MIB).saturating_sub(s.local_used_bytes.div_ceil(MIB) + 512);
        let global = 4800u64.saturating_sub(s.global_used_bytes.div_ceil(MIB));
        let base = u128::from(local.min(global) * MIB);
        assert_eq!(u128::from(l.remaining(obs)), base.saturating_sub(charge));
        if charge > base {
            let event = l.last_shortfall.unwrap();
            assert_eq!(event.generation, s.generation);
            assert!(event.charged_bytes >= l.charge());
        }
    } else {
        assert_eq!(credited, 0);
    }
}

#[test]
fn exact_bytes_bounds_and_checked_ids() {
    let m = manager();
    let t = base_time();
    let mut s = snapshot(1, t, 638);
    s.budget_bytes += MIB - 1;
    s.global_used_bytes -= 1;
    m.publish(s, &[]).unwrap();
    denied(m.reserve(Request::Essential, 0), Error::ZeroSize);
    denied(
        m.reserve(Request::Essential, u64::MAX),
        Error::InsufficientMargin,
    );
    assert_eq!(bytes_to_mib_ceil(u64::MAX), u64::MAX / MIB + 1);
    assert_eq!(mib_to_bytes(u64::MAX), None);
    assert_eq!(mib_to_bytes(256), Some(CHUNK));
    let one = m.reserve(Request::Essential, 1).unwrap();
    let odd = m.reserve(Request::Essential, MIB + 3).unwrap();
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(637 * MIB - 4));
    drop((one, odd));
    m.lock().unwrap().last_id = u64::MAX - 1;
    let last = m.reserve(Request::Essential, 638 * MIB).unwrap();
    assert_eq!(last.id().serial, u64::MAX);
    denied(m.reserve(Request::Essential, 1), Error::InsufficientMargin);
    drop(last);
    denied(m.reserve(Request::Essential, 1), Error::Overflow);
    audit(&m);
}

#[test]
fn explicit_lifecycle_and_raii() {
    let m = manager();
    feed(&m, base_time(), 1, 638);
    let a = m.reserve(Request::Essential, CHUNK).unwrap();
    let id = a.id();
    assert_eq!(m.release(id), Err(Error::InvalidState(Phase::Pending)));
    drop(a);
    assert_eq!(m.phase(id), Ok(Phase::Cancelled));
    assert_eq!(m.confirm(id), Err(Error::InvalidState(Phase::Cancelled)));
    let b = m.reserve(Request::Essential, CHUNK).unwrap();
    let other = manager();
    assert_eq!(other.cancel(b.id()), Err(Error::UnknownId));
    audit(&other);
    let id = b.id();
    m.confirm(id).unwrap();
    drop(b);
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(382 * MIB));
    assert_eq!(m.confirm(id), Err(Error::InvalidState(Phase::Confirmed)));
    assert_eq!(m.cancel(id), Err(Error::InvalidState(Phase::Confirmed)));
    m.release(id).unwrap();
    assert_eq!(m.release(id), Err(Error::InvalidState(Phase::Released)));
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(638 * MIB));
    audit(&m);
}

#[test]
fn invalid_stale_future_and_out_of_order() {
    let m = Manager::new().unwrap();
    assert_eq!(m.lock().unwrap().ttl, Duration::from_millis(500));
    assert_eq!(
        m.lock().unwrap().max_terminal_records,
        DEFAULT_MAX_TERMINAL_RECORDS
    );
    denied(m.reserve(Request::Essential, 1), Error::NoTelemetry);
    let now = Instant::now();
    let old = snapshot(1, now - Duration::from_secs(2), 638);
    assert_eq!(m.publish(old, &[]), Err(Error::Expired));
    denied(m.reserve(Request::Essential, 1), Error::Expired);
    let t = now - Duration::from_millis(50);
    feed(&m, t, 2, 638);
    let p = m.reserve(Request::Essential, 1).unwrap();
    let s = snapshot(3, tick(t, 3), 638);
    let mut corrupt = s;
    corrupt.local_used_bytes = u64::MAX;
    assert_eq!(m.publish(corrupt, &[]), Err(Error::InvalidTelemetry));
    denied(m.reserve(Request::Essential, 1), Error::InvalidTelemetry);
    assert_eq!(m.publish(s, &[]), Err(Error::OutOfOrder));
    let mut future = s;
    future.generation = 4;
    future.captured_at = now + Duration::from_secs(60);
    assert_eq!(m.publish(future, &[]), Err(Error::InvalidTelemetry));
    feed(&m, t, 5, 638);
    assert_eq!(
        m.publish(snapshot(4, tick(t, 6), 638), &[]),
        Err(Error::OutOfOrder)
    );
    assert_eq!(
        m.publish(snapshot(6, tick(t, 4), 638), &[]),
        Err(Error::OutOfOrder)
    );
    assert_eq!(m.phase(p.id()), Ok(Phase::Pending));
    // Deterministically exercise actual admission at the TTL boundary under the lock.
    let stamp = tick(t, 5);
    let mut l = m.lock().unwrap();
    let admitted = l.admit(Request::Essential, 1, stamp + DEFAULT_TTL).unwrap();
    l.transition(admitted, Phase::Cancelled).unwrap();
    assert_eq!(
        l.admit(
            Request::Essential,
            1,
            stamp + DEFAULT_TTL + Duration::from_nanos(1)
        ),
        Err(Error::Expired)
    );
    drop(l);
    drop(p);
    audit(&m);
}

#[test]
fn invalid_raw_bounds_invalidate_existing_admission() {
    for (budget, local, global) in [
        (0, 0, 0),
        (MIB - 1, 0, 0),
        (6144 * MIB + 1, 0, 0),
        (5739 * MIB, 6144 * MIB + 1, 0),
        (5739 * MIB, 0, 6144 * MIB + 1),
    ] {
        let m = manager();
        let t = base_time();
        feed(&m, t, 1, 638);
        let mut s = snapshot(2, tick(t, 2), 638);
        (s.budget_bytes, s.local_used_bytes, s.global_used_bytes) = (budget, local, global);
        assert_eq!(m.publish(s, &[]), Err(Error::InvalidTelemetry));
        denied(m.reserve(Request::Essential, 1), Error::InvalidTelemetry);
        audit(&m);
    }
}

#[test]
fn only_distinct_measurements_advance_recovery_and_optional_checks_live_margin() {
    let m = manager();
    let t = base_time();
    let pressures = [
        Pressure::Critical,
        Pressure::Critical,
        Pressure::Elevated,
        Pressure::Elevated,
        Pressure::Elevated,
        Pressure::Normal,
    ];
    for (i, expected) in pressures.into_iter().enumerate() {
        let g = i as u64 + 1;
        let s = snapshot(g, tick(t, g), 1500);
        m.publish(s, &[]).unwrap();
        for _ in 0..8 {
            assert_eq!(m.publish(s, &[]), Err(Error::OutOfOrder));
            assert_eq!(
                m.publish(
                    Snapshot {
                        generation: g + 1,
                        ..s
                    },
                    &[]
                ),
                Err(Error::OutOfOrder)
            );
            assert_eq!(m.status().unwrap().pressure, Ok(expected));
        }
        if expected != Pressure::Normal {
            denied(m.reserve(Request::Optional, 1), Error::OptionalDenied);
        }
        audit(&m);
    }
    let x = m.reserve(Request::Optional, 699 * MIB).unwrap();
    denied(m.reserve(Request::Optional, 1), Error::OptionalDenied);
    let y = m.reserve(Request::Essential, 601 * MIB).unwrap();
    feed(&m, t, 7, 1500);
    assert_eq!(m.status().unwrap().pressure, Ok(Pressure::Critical));
    drop((x, y));
    denied(m.reserve(Request::Optional, 1), Error::OptionalDenied);
    for g in 8..=13 {
        feed(&m, t, g, 1500);
    }
    let opt = m.reserve(Request::Optional, 1).unwrap();
    drop(opt);
    audit(&m);
}

#[test]
fn a_gap_resets_recovery_even_without_intervening_requests() {
    let m = Manager::new().unwrap();
    let t = base_time();
    let mut l = m.lock().unwrap();
    for g in 1..=6 {
        l.publish(snapshot(g, tick(t, g), 1500), &[], tick(t, g))
            .unwrap();
    }
    assert_eq!(l.observation.unwrap().pressure, Pressure::Normal);
    let after = t + Duration::from_secs(1);
    l.publish(snapshot(7, after, 1500), &[], after).unwrap();
    assert_eq!(l.observation.unwrap().pressure, Pressure::Critical);
    drop(l);
    audit(&m);
}

#[test]
fn lower_budget_records_shortfall_and_preserves_ownership() {
    let m = manager();
    let t = base_time();
    feed(&m, t, 1, 638);
    let a = m.reserve(Request::Essential, CHUNK).unwrap();
    let b = m.reserve(Request::Essential, CHUNK).unwrap();
    m.confirm(b.id()).unwrap();
    let mut lower = snapshot(2, tick(t, 2), 638);
    lower.budget_bytes = (512 + 100) * MIB;
    m.publish(lower, &[]).unwrap();
    let view = m.status().unwrap();
    assert_eq!(view.remaining_bytes, Ok(0));
    assert_eq!(
        view.last_shortfall.unwrap(),
        Shortfall {
            generation: 2,
            captured_at: lower.captured_at,
            charged_bytes: 2 * CHUNK,
            budget_margin_bytes: 100 * MIB
        }
    );
    denied(m.reserve(Request::Essential, 1), Error::InsufficientMargin);
    assert_eq!(m.phase(a.id()), Ok(Phase::Pending));
    assert_eq!(m.phase(b.id()), Ok(Phase::Confirmed));
    audit(&m);
    m.cancel(a.id()).unwrap();
    denied(m.reserve(Request::Essential, 1), Error::InsufficientMargin);
    feed(&m, t, 3, 638);
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(382 * MIB));
    m.release(b.id()).unwrap();
    assert!(m.status().unwrap().last_shortfall.is_some());
    audit(&m);
}

#[test]
fn reconciliation_requires_per_snapshot_evidence_in_both_counters() {
    let m = manager();
    let t = base_time();
    feed(&m, t, 1, 638);
    let a = m.reserve(Request::Essential, CHUNK).unwrap();
    let id = a.id();
    let b = m.reserve(Request::Essential, 1).unwrap();
    m.confirm(id).unwrap();
    drop(a);
    // The historical capture predates confirmation even though delivery follows it.
    let mut s = snapshot(2, tick(t, 2), 382);
    s.local_used_bytes = CHUNK;
    assert_eq!(m.publish(s, &[id]), Err(Error::InvalidAttribution));
    audit(&m);
    let mut newest = |g| {
        s.generation = g;
        s.captured_at = Instant::now();
        s
    };
    m.publish(newest(3), &[]).unwrap();
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(126 * MIB - 1));
    assert_eq!(
        m.publish(newest(4), &[b.id()]),
        Err(Error::InvalidAttribution)
    );
    assert_eq!(
        m.publish(newest(5), &[id, id]),
        Err(Error::InvalidAttribution)
    );
    let tiny = Snapshot {
        local_used_bytes: CHUNK - 1,
        ..newest(6)
    };
    assert_eq!(m.publish(tiny, &[id]), Err(Error::InvalidAttribution));
    m.publish(newest(7), &[id]).unwrap();
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(382 * MIB - 1));
    assert_eq!(m.status().unwrap().confirmed_bytes, CHUNK);
    audit(&m);
    m.publish(newest(8), &[]).unwrap(); // credit expires, confirmed and pending survive
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(126 * MIB - 1));
    m.publish(newest(9), &[id]).unwrap();
    m.release(id).unwrap(); // observation still contains these bytes
    assert_eq!(m.status().unwrap().remaining_bytes, Ok(382 * MIB - 1));
    assert_eq!(m.status().unwrap().credited_bytes, 0);
    drop(b);
    audit(&m);
}

#[test]
fn poison_fails_closed_including_pending_drop() {
    let m = manager();
    feed(&m, base_time(), 1, 638);
    let p = m.reserve(Request::Essential, CHUNK).unwrap();
    let id = p.id();
    let worker = m.clone();
    assert!(
        thread::spawn(move || {
            let _held = worker.lock().unwrap();
            panic!("deliberate test poison");
        })
        .join()
        .is_err()
    );
    drop(p);
    denied(m.reserve(Request::Essential, 1), Error::Poisoned);
    assert_eq!(m.confirm(id), Err(Error::Poisoned));
    assert_eq!(m.status().unwrap_err(), Error::Poisoned);
    audit(&m);
}

#[test]
fn workers_keep_all_winning_reservations_live_until_join() {
    const ROUNDS: usize = 48;
    for workers in [1usize, 2, 4, 6, 12] {
        for _ in 0..ROUNDS {
            let m = manager();
            // Replay the raw plateau counters from 8.3C as a CPU fixture.
            m.publish(
                Snapshot {
                    generation: 1,
                    captured_at: base_time(),
                    budget_bytes: 6_018_170_880,
                    local_used_bytes: 4_295_163_904,
                    global_used_bytes: 4_363_255_808,
                },
                &[],
            )
            .unwrap();
            assert_eq!(m.status().unwrap().remaining_bytes, Ok(638 * MIB));
            audit(&m);
            let gate = Barrier::new(workers);
            let results: Vec<_> = thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(|| {
                            gate.wait();
                            let result = m.reserve(Request::Essential, CHUNK);
                            audit(&m);
                            result
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let wins = workers.min(2);
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), wins);
            assert_eq!(
                results
                    .iter()
                    .filter(|r| matches!(r, Err(Error::InsufficientMargin)))
                    .count(),
                workers - wins
            );
            assert_eq!(
                m.status().unwrap().remaining_bytes,
                Ok(638 * MIB - wins as u64 * CHUNK)
            );
            drop(results);
            assert_eq!(m.status().unwrap().remaining_bytes, Ok(638 * MIB));
            audit(&m);
        }
        println!(
            "workers={workers} rounds={ROUNDS} wins_per_round={} denied_per_round={} remaining_mib={}",
            workers.min(2),
            workers.saturating_sub(2),
            638 - 256 * workers.min(2)
        );
    }
}

#[test]
fn concurrent_confirm_cancel_and_new_generation() {
    for _ in 0..48 {
        let m = manager();
        let t = base_time();
        feed(&m, t, 1, 638);
        let p = m.reserve(Request::Essential, CHUNK).unwrap();
        let id = p.id();
        let gate = Barrier::new(3);
        let (confirm, cancel) = thread::scope(|scope| {
            let confirm = scope.spawn(|| {
                gate.wait();
                m.confirm(id)
            });
            let cancel = scope.spawn(|| {
                gate.wait();
                m.cancel(id)
            });
            gate.wait();
            feed(&m, t, 2, 638);
            (confirm.join().unwrap(), cancel.join().unwrap())
        });
        drop(p);
        match (confirm, cancel) {
            (Ok(()), Err(Error::InvalidState(Phase::Confirmed))) => {
                assert_eq!(m.status().unwrap().remaining_bytes, Ok(382 * MIB));
                m.release(id).unwrap();
            }
            (Err(Error::InvalidState(Phase::Cancelled)), Ok(())) => {
                assert_eq!(m.phase(id), Ok(Phase::Cancelled))
            }
            other => panic!("nonlinearizable outcome: {other:?}"),
        }
        assert_eq!(m.status().unwrap().remaining_bytes, Ok(638 * MIB));
        audit(&m);
    }
}

#[test]
fn concurrent_budget_cut_and_admission_are_indivisible() {
    for _ in 0..48 {
        let m = manager();
        let t = base_time();
        feed(&m, t, 1, 638);
        let cut = snapshot(2, tick(t, 2), 100);
        let gate = Barrier::new(2);
        let result = thread::scope(|scope| {
            let requester = scope.spawn(|| {
                gate.wait();
                m.reserve(Request::Essential, CHUNK)
            });
            gate.wait();
            m.publish(cut, &[]).unwrap();
            requester.join().unwrap()
        });
        let state = m.status().unwrap();
        match result {
            Ok(pending) => {
                assert_eq!(state.last_shortfall.unwrap().generation, 2);
                assert_eq!(state.remaining_bytes, Ok(0));
                denied(m.reserve(Request::Essential, 1), Error::InsufficientMargin);
                audit(&m);
                drop(pending);
            }
            Err(Error::InsufficientMargin) => {
                assert_eq!(state.last_shortfall, None);
                assert_eq!(state.pending_bytes, 0);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(m.status().unwrap().remaining_bytes, Ok(100 * MIB));
        audit(&m);
    }
}

#[test]
fn terminal_records_are_bounded_while_active_reservations_remain() {
    const TERMINAL_LIMIT: usize = 3;
    const ACTIVE_COUNT: usize = 2;
    let m = Manager::with_limits(Duration::from_secs(60), TERMINAL_LIMIT).unwrap();
    feed(&m, base_time(), 1, 638);
    let active: Vec<_> = (0..ACTIVE_COUNT)
        .map(|_| m.reserve(Request::Essential, 1).unwrap())
        .collect();

    for index in 0..12 {
        let pending = m.reserve(Request::Essential, 1).unwrap();
        let id = pending.id();
        if index % 2 == 0 {
            m.cancel(id).unwrap();
        } else {
            m.confirm(id).unwrap();
            m.release(id).unwrap();
        }
        drop(pending);

        let ledger = m.lock().unwrap();
        assert!(ledger.entries.len() <= TERMINAL_LIMIT + ACTIVE_COUNT);
        assert_eq!(
            ledger.terminal_order.len(),
            ledger
                .entries
                .values()
                .filter(|e| { matches!(e.phase, Phase::Cancelled | Phase::Released) })
                .count()
        );
    }
    drop(active);
}

#[test]
fn purged_terminal_records_are_unknown_but_recent_transitions_remain_invalid() {
    let m = Manager::with_limits(Duration::from_secs(60), 1).unwrap();
    feed(&m, base_time(), 1, 638);

    let first = m.reserve(Request::Essential, 1).unwrap();
    let first_id = first.id();
    m.cancel(first_id).unwrap();
    assert_eq!(
        m.cancel(first_id),
        Err(Error::InvalidState(Phase::Cancelled))
    );
    drop(first);

    let second = m.reserve(Request::Essential, 1).unwrap();
    let second_id = second.id();
    m.cancel(second_id).unwrap();
    assert_eq!(m.phase(first_id), Err(Error::UnknownId));
    assert_eq!(
        m.cancel(second_id),
        Err(Error::InvalidState(Phase::Cancelled))
    );
    drop(second);
}
