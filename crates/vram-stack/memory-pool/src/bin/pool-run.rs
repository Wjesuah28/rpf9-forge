#![forbid(unsafe_code)]
use memory_pool::{AllocationId, Error, Fit, Pool};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::sync::{Barrier, Mutex};
use std::thread;
use std::time::Instant;

#[derive(Clone, Copy)]
enum Op {
    Alloc(usize, u64, u64),
    Free(usize),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Alloc(u64, u64),
    Denied,
    Free,
    Skipped,
}
#[derive(Clone, Copy)]
enum Slot {
    Empty,
    Rejected,
    Live(AllocationId),
}
struct Machine {
    pool: Pool,
    slots: Vec<Slot>,
    cursor: usize,
}
impl Machine {
    fn new(fit: Fit, parent: u64, slots: usize) -> Self {
        Self {
            pool: Pool::new(fit, parent, (256 * 1048576 / parent) as usize, 256).unwrap(),
            slots: vec![Slot::Empty; slots],
            cursor: 0,
        }
    }
    fn step(&mut self, ops: &[Op]) -> Outcome {
        let op = ops[self.cursor];
        self.cursor += 1;
        match op {
            Op::Alloc(i, bytes, align) => {
                assert!(matches!(self.slots[i], Slot::Empty));
                match self.pool.allocate(bytes, align) {
                    Ok(r) => {
                        self.slots[i] = Slot::Live(r.id);
                        Outcome::Alloc(r.parent.serial(), r.offset)
                    }
                    Err(Error::Capacity) => {
                        self.slots[i] = Slot::Rejected;
                        Outcome::Denied
                    }
                    other => panic!("invalid test operation: {other:?}"),
                }
            }
            Op::Free(i) => match std::mem::replace(&mut self.slots[i], Slot::Empty) {
                Slot::Live(id) => {
                    self.pool.free(id).unwrap();
                    Outcome::Free
                }
                Slot::Rejected => Outcome::Skipped,
                Slot::Empty => panic!("trace double free"),
            },
        }
    }
}
fn proc_kib(key: &str) -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}
fn latency(prefix: &str, mut ns: Vec<u64>) {
    assert!(!ns.is_empty());
    ns.sort_unstable();
    for pct in [50usize, 95, 99, 100] {
        println!(
            "{prefix}_p{pct}_ns={}",
            ns[(ns.len() * pct).div_ceil(100) - 1]
        );
    }
}
fn main() {
    let args: Vec<_> = env::args().collect();
    assert_eq!(
        args.len(),
        5,
        "usage: pool-run trace parent_MiB first|best workers"
    );
    let fit = match args[3].as_str() {
        "first" => Fit::First,
        "best" => Fit::Best,
        _ => panic!("bad fit"),
    };
    let mib: u64 = args[2].parse().unwrap();
    let n: usize = args[4].parse().unwrap();
    assert!([4, 16, 64, 256].contains(&mib) && [1, 2, 4, 6, 12].contains(&n));
    let parent = mib * 1048576;
    let mut max_slot = 0;
    let mut ops = Vec::new();
    for line in fs::read_to_string(&args[1]).unwrap().lines() {
        let mut f = line.split_whitespace();
        let kind = f.next().unwrap();
        let i: usize = f.next().unwrap().parse().unwrap();
        max_slot = max_slot.max(i);
        ops.push(match kind {
            "A" => Op::Alloc(
                i,
                f.next().unwrap().parse().unwrap(),
                f.next().unwrap().parse().unwrap(),
            ),
            "F" => Op::Free(i),
            _ => panic!("unknown op"),
        });
        assert!(f.next().is_none());
    }
    let make = || Machine::new(fit, parent, max_slot + 1);
    let machine = Mutex::new(make());
    let gate = Barrier::new(n);
    let baseline = proc_kib("VmRSS:");
    // Requests claim the next immutable trace entry under the allocator lock.
    // Each worker performs an equal quota (+/-1). Arrival order cannot change the input.
    let mut samples = thread::scope(|scope| {
        let mut joins = Vec::new();
        for worker in 0..n {
            let quota = ops.len() / n + usize::from(worker < ops.len() % n);
            let (gate, machine, ops) = (&gate, &machine, &ops);
            joins.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(quota);
                gate.wait();
                for _ in 0..quota {
                    let begin = Instant::now();
                    let (i, result) = {
                        let mut m = machine.lock().unwrap();
                        let i = m.cursor;
                        (i, m.step(ops))
                    };
                    local.push((i, result, begin.elapsed().as_nanos() as u64));
                }
                local
            }));
        }
        joins
            .into_iter()
            .flat_map(|j| j.join().unwrap())
            .collect::<Vec<_>>()
    });
    let rss_hwm = proc_kib("VmHWM:");
    let rss_after = proc_kib("VmRSS:");
    let timed = machine.into_inner().unwrap();
    timed.pool.verify().unwrap();
    assert_eq!(timed.cursor, ops.len());
    assert_eq!(timed.pool.stats().active, 0);
    drop(timed);
    samples.sort_unstable_by_key(|s| s.0);

    // Separate replay for instrumentation; do not time partition checks or statistics.
    let mut m = make();
    let (mut admitted, mut denied, mut skipped, mut frees) = (0, 0, 0, 0);
    let mut alloc_ns = Vec::new();
    let mut free_ns = Vec::new();
    let mut seen = BTreeSet::new();
    let (mut parents, mut reused_parent, mut reused_offset) = (0, 0, 0);
    let (mut peak_payload, mut peak_occupied, mut peak_internal, mut peak_free) = (0, 0, 0, 0);
    let (mut worst_external, mut free_at_worst, mut largest_at_worst) = (0, 0, 0);
    let (mut payload_time, mut commit_time, mut external_time, mut free_time) =
        (0u128, 0u128, 0u128, 0u128);
    for (i, result, ns) in samples {
        assert_eq!(i, m.cursor);
        assert_eq!(m.step(&ops), result, "nondeterministic placement at {i}");
        if n == 1 || i % 128 == 0 {
            m.pool.verify().unwrap();
        }
        let s = m.pool.stats();
        match result {
            Outcome::Alloc(id, off) => {
                admitted += 1;
                alloc_ns.push(ns);
                reused_parent += usize::from(s.parents == parents);
                reused_offset += usize::from(!seen.insert((id, off)));
            }
            Outcome::Denied => {
                denied += 1;
                alloc_ns.push(ns);
            }
            Outcome::Free => {
                frees += 1;
                free_ns.push(ns);
            }
            Outcome::Skipped => skipped += 1,
        }
        parents = s.parents;
        peak_payload = peak_payload.max(s.payload);
        peak_occupied = peak_occupied.max(s.occupied);
        peak_internal = peak_internal.max(s.internal);
        peak_free = peak_free.max(s.available);
        if i == 0 || s.external > worst_external {
            worst_external = s.external;
            free_at_worst = s.available;
            largest_at_worst = s.largest;
        }
        payload_time += u128::from(s.payload);
        commit_time += u128::from(s.committed);
        external_time += u128::from(s.external);
        free_time += u128::from(s.available);
    }
    m.pool.verify().unwrap();
    assert_eq!((admitted, denied), (frees, skipped));
    let end = m.pool.stats();
    assert_eq!(
        (end.active, end.external, end.available),
        (0, 0, end.committed)
    );
    for id in m.pool.parents().collect::<Vec<_>>() {
        m.pool.remove_parent(id).unwrap();
    }
    assert_eq!(m.pool.stats().committed, 0);
    println!(
        "ops={}\nadmitted={admitted}\ndenied={denied}\nfreed={frees}\nskipped={skipped}\nparents={parents}",
        ops.len()
    );
    println!(
        "committed_peak={}\npayload_peak={peak_payload}\noccupied_peak={peak_occupied}\ninternal_peak={peak_internal}\nfree_peak={peak_free}",
        end.committed
    );
    println!(
        "external_peak={worst_external}\nfree_at_external_peak={free_at_worst}\nlargest_at_external_peak={largest_at_worst}\nlargest_after_drain={}",
        end.largest
    );
    println!(
        "payload_byte_ops={payload_time}\ncommitted_byte_ops={commit_time}\nexternal_byte_ops={external_time}\nfree_byte_ops={free_time}"
    );
    println!(
        "parent_reuses={reused_parent}\noffset_reuses={reused_offset}\nfinal_regions={}\nfinal_committed=0",
        end.active
    );
    println!("rss_before_kib={baseline}\nrss_after_kib={rss_after}\nrss_hwm_kib={rss_hwm}");
    latency("alloc", alloc_ns);
    latency("free", free_ns);
}
