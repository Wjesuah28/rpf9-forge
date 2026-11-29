#![forbid(unsafe_code)]
use memory_pool::Fit;
use pool_retention_refined::{
    Class, Config, Engine, Error, Evidence, Key, MIB, Outcome, RequestResult, State, Strategy,
};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    time::Instant,
};
use vram_policy::{Pressure, Sample};

#[derive(Clone, Copy, Debug)]
enum Op {
    Telemetry(u64, u64, u64),
    Tick,
    Ask(u64, u64, Class, bool),
    Retire(u64, u64),
    Done(u64),
    Destroy(u64),
    Quarantine(u64),
    Close,
    Invalid(u64, u64),
}
type Trace = Vec<(u64, Op)>;
fn trace(name: &str, parent: u64, workers: u64) -> Trace {
    let mut ops = Vec::new();
    let mut serial = 0;
    let mut fence = 0;
    let end = match name {
        "T1" => 32_000,
        "T2" => 41_000,
        "T3" => 24_000,
        "T4" => 24_000,
        "V1" | "V2" | "V3" | "V4" => 38_000,
        _ => 12_000,
    };
    for t in (0..=end).step_by(250) {
        let paused = name == "V5" && (2000..=3250).contains(&t);
        if !paused {
            let global = if name == "V3" {
                match t {
                    6000..=8499 => 4100,
                    8500..=11999 => 4670,
                    _ => 1000,
                }
            } else {
                1000
            };
            ops.push((t, Op::Telemetry(t / 250 + 1, t, global)));
        }
        ops.push((t, Op::Tick));
    }
    let mut group = |at: u64, count: u64, hold: u64, size: u64, class: Class, dedicated: bool| {
        let first = serial + 1;
        fence += 1;
        for _ in 0..count {
            serial += 1;
            ops.push((at, Op::Ask(serial, size, class, dedicated)));
        }
        for r in first..=serial {
            ops.push((at + hold, Op::Retire(r, fence)));
        }
        // Fence IDs are reassigned by retirement order below.
        let token = fence;
        ops.push((at + hold + 50, Op::Done(token)));
        for r in first..=serial {
            ops.push((at + hold + 65, Op::Destroy(r)));
        }
        first
    };
    match name {
        "V1" => {
            for t in [2000, 4900, 7800, 16200, 24700, 33600] {
                group(t, 7, 575, parent / 2 + 17, Class::Dynamic, false);
            }
        }
        "V2" => {
            for (t, n) in [
                (1500, 12),
                (4700, 9),
                (7900, 2),
                (12100, 2),
                (16100, 1),
                (27300, 7),
            ] {
                group(t, n, 475, parent / 2 + 17, Class::Dynamic, false);
            }
        }
        "V3" => {
            for t in [2200, 5400, 15200, 19200] {
                group(t, 10, 1000, parent / 2 + 17, Class::Dynamic, false);
                group(t + 50, 7, 1250, parent / 2 + 19, Class::Transient, false);
            }
        }
        "V4" => {
            for (t, n) in [(2000, 1), (4100, 3), (7200, 1), (13500, 2)] {
                group(t, 1, 19000 - t, 257, Class::Persistent, false);
                group(t + 1, n, 725, parent - 1024, Class::Dynamic, false);
            }
        }
        "V5" => {
            group(2750, 1, 200, parent / 2 + 17, Class::Dynamic, false);
            group(4350, 2, 450, parent / 2 + 17, Class::Dynamic, false);
            let id = group(8250, 1, 400, parent / 2 + 17, Class::Dynamic, false);
            group(8300, 1, 400, parent / 2 + 17, Class::Dynamic, false);
            ops.push((8275, Op::Quarantine(id)));
        }
        "T1" => {
            group(
                2000,
                4 * workers,
                500,
                parent * 3 / 4 + 17,
                Class::Dynamic,
                false,
            );
        }
        "T2" => {
            for t in (2000..36_000).step_by(3800) {
                group(t, 3 * workers, 750, parent / 2 + 17, Class::Dynamic, false);
            }
        }
        "T3" => {
            group(2000, 8, 500, parent * 3 / 4 + 17, Class::Dynamic, false);
            group(6700, 2, 350, parent / 2 + 17, Class::Transient, true);
            group(15000, 6, 400, parent / 2 + 17, Class::Dynamic, false);
        }
        "T4" => {
            for t in (2000..12000).step_by(2000) {
                group(t, 1, 14500 - t, 257, Class::Persistent, false);
                group(t + 1, 1, 300, parent - 1024, Class::Dynamic, false);
            }
        }
        "T5" => {
            group(2000, 2, 3500, parent / 2 + 17, Class::Dynamic, false);
            group(4000, 2, 1000, parent / 2 + 17, Class::Dynamic, false);
        }
        "T6" => {
            group(2750, 1, 200, parent / 2 + 17, Class::Dynamic, false);
            group(5000, 2, 400, parent / 2 + 17, Class::Dynamic, false);
        }
        "T7" => {
            group(2000, 2, 500, parent / 2 + 17, Class::Dynamic, false);
            let id = group(8250, 1, 400, parent / 2 + 17, Class::Dynamic, false);
            // The timestamp, rather than append order, determines the replay order.
            group(8300, 1, 400, parent / 2 + 17, Class::Dynamic, false);
            ops.push((8275, Op::Quarantine(id)));
        }
        _ => unreachable!(),
    }
    if name == "T6" {
        ops.extend([
            (1500, Op::Telemetry(7, 1500, 1000)),
            (1750, Op::Telemetry(3, 1750, 1000)),
            (3501, Op::Invalid(16, 3501)),
        ]);
    }
    ops.extend([
        (end + 250, Op::Close),
        (end + 250, Op::Tick),
        (end + 500, Op::Telemetry(end / 250 + 3, end + 500, 1000)),
        (end + 500, Op::Tick),
    ]);
    ops.sort_by_key(|(t, _)| *t);
    let mut fences = BTreeMap::new();
    let mut count = 0;
    for (_, op) in &mut ops {
        if let Op::Retire(_, f) = op {
            *f = *fences.entry(*f).or_insert_with(|| {
                count += 1;
                count
            });
        } else if let Op::Done(f) = op {
            *f = fences[f];
        }
    }
    ops
}

struct Areas {
    last: u64,
    prior_committed: u64,
    prior_retained: u64,
    committed: u128,
    retained: u128,
}
impl Areas {
    fn sample(&mut self, t: u64, s: pool_retention_refined::Stats) {
        self.committed += u128::from(self.prior_committed) * u128::from(t - self.last);
        self.retained += u128::from(self.prior_retained) * u128::from(t - self.last);
        self.last = t;
        self.prior_committed = s.committed;
        self.prior_retained = s.retained;
    }
}
fn sample(global: u64) -> Sample {
    Sample {
        budget_mib: 5739,
        usage_mib: 0,
        global_mib: global,
        pending_mib: 0,
    }
}
fn profile(
    path: &Path,
    name: &str,
    size: u64,
    workers: u64,
    seg: bool,
    mode: Strategy,
    ops: &Trace,
) {
    let mut e = Engine::new(Config {
        strategy: mode,
        fit: Fit::Best,
        segregate: seg,
        warm_floor: false,
        backoff: [1, 2, 4],
        max_parents: 256,
        max_records: 384,
        max_resources: 256,
    })
    .unwrap();
    e.bind_owner(1, 1).unwrap();
    let mut evictions = BufWriter::new(
        File::create(path.join(format!(
            "{name}-{size}-{workers}-{seg}-{mode:?}.evictions.csv"
        )))
        .unwrap(),
    );
    writeln!(evictions,"ms,stage,outcome,id,class,size,type,heap,primary,applicable,base,dynamic,working,heat,backoff,age,min,ttl,pressure,margin,quota,target,retained,evicting,debt,protected,competing_classes,current_pressure,current_margin,current_retained,current_evicting,current_debt,weight").unwrap();
    let mut batches: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for &(_, op) in ops {
        if let Op::Retire(id, f) = op {
            batches.entry(f).or_default().push(id);
        }
    }
    let mut submitted = std::collections::BTreeSet::new();
    let label = format!("{name}-{size}-{workers}-{seg}-{mode:?}");
    let mut events =
        BufWriter::new(File::create(path.join(format!("{label}.events.csv"))).unwrap());
    writeln!(events,"time_ms,event,pressure,quota,target,excess,committed,payload,padding,occupied,retired,free,retained,evicting,quarantined,pending,debt,dedicated,external,largest,retained_parents,evicting_parents,quarantined_parents,active_records,terminal_records,cpu_ns").unwrap();
    let mut area = Areas {
        last: 0,
        prior_committed: 0,
        prior_retained: 0,
        committed: 0,
        retained: 0,
    };
    let mut maxima = [0u64; 13];
    let mut rejected = 0;
    let mut finishes: BTreeMap<(u64, u64), Outcome> = BTreeMap::new();
    let mut cpu = Vec::new();
    let mut maintenance_cpu = Vec::new();
    let (mut critical_start, mut drain) = (None, 0);
    let mut pressure = Pressure::Critical;
    let mut closing_at = None;
    let mut close_ms = 0;
    let mut admitted = 0;
    for &(at, op) in ops {
        // Process acknowledgements at their own timestamps, before the next input.
        while let Some((&(t, id), &result)) = finishes.first_key_value() {
            if t > at {
                break;
            }
            finishes.pop_first();
            e.time(t).unwrap();
            let start = Instant::now();
            e.release(id, result).unwrap();
            eviction(&mut evictions, t, "ACK", &format!("{result:?}"), id, &e);
            let ns = start.elapsed().as_nanos() as u64;
            cpu.push(ns);
            let s = e.stats();
            area.sample(t, s);
            e.verify().unwrap();
            record(&mut events, t, &format!("Ack_{id}_{result:?}"), &e, s, ns);
            if let Some(start) = critical_start
                && s.retained == 0
                && s.evicting == 0
            {
                drain = drain.max(t - start);
                critical_start = None;
            }
        }
        {
            let e = &mut e;
            e.time(at).unwrap();
            let begin = Instant::now();
            match op {
                Op::Telemetry(g, t, global) => {
                    if let Err(error) = e.snapshot(g, t, sample(global)) {
                        assert!(matches!(error, Error::Order | Error::Stale));
                    }
                }
                Op::Invalid(g, t) => {
                    assert_eq!(
                        e.snapshot(
                            g,
                            t,
                            Sample {
                                budget_mib: 0,
                                ..sample(1000)
                            }
                        ),
                        Err(Error::Stale)
                    );
                }
                Op::Tick => {}
                Op::Ask(id, bytes, class, d) => {
                    let key = Key {
                        size: size * MIB,
                        kind: 1,
                        heap: 0,
                        class,
                    };
                    match e.request(id, key, bytes, 256, d) {
                        Ok(RequestResult::Placed) => admitted += 1,
                        Ok(RequestResult::Allocate(id)) => {
                            // Simulated owner response, after the reservation transaction.
                            let pending = e.stats();
                            maxima[10] = maxima[10].max(pending.pending);
                            e.verify().unwrap();
                            record(
                                &mut events,
                                at,
                                &format!("AllocationPending_{id}"),
                                e,
                                pending,
                                0,
                            );
                            e.allocation(id, Outcome::Confirmed).unwrap();
                            admitted += 1;
                        }
                        Err(error) => {
                            assert!(matches!(
                                error,
                                Error::Frozen | Error::Capacity | Error::Stale
                            ));
                            rejected += 1;
                        }
                    }
                }
                Op::Retire(_, f) => {
                    if !e.admission_frozen() && !submitted.contains(&f) {
                        let ids: Vec<_> = batches[&f]
                            .iter()
                            .copied()
                            .filter(|&id| {
                                e.parent_of(id)
                                    .is_some_and(|p| e.state(p) != Some(State::Quarantined))
                            })
                            .collect();
                        if !ids.is_empty() {
                            let k = key_for(f);
                            e.prepare_batch(k, &ids).unwrap();
                            e.sent(k).unwrap();
                            for id in ids {
                                assert_eq!(e.destroyed(id), Err(Error::Unsafe));
                            }
                            submitted.insert(f);
                        }
                    }
                }
                Op::Done(f) => {
                    if submitted.remove(&f) {
                        e.observe_completion(key_for(f)).unwrap();
                    }
                }
                Op::Destroy(id) => {
                    if let Some(p) = e.parent_of(id)
                        && e.state(p) != Some(State::Quarantined)
                    {
                        e.destroyed(id).unwrap();
                    }
                }
                Op::Quarantine(id) => {
                    e.quarantine(e.parent_of(id).unwrap()).unwrap();
                }
                Op::Close => {
                    e.close();
                    closing_at = Some(at);
                }
            }
            cpu.push(begin.elapsed().as_nanos() as u64);
        }
        let start = Instant::now();
        let victims = if matches!(op, Op::Tick | Op::Destroy(_) | Op::Close) {
            e.maintenance()
        } else {
            Vec::new()
        };
        let ns = start.elapsed().as_nanos() as u64;
        if matches!(op, Op::Tick | Op::Destroy(_) | Op::Close) {
            maintenance_cpu.push(ns);
        }
        for id in victims {
            // T7 exercises ambiguous free only at final cleanup after the request race.
            let result = if name == "V5" && matches!(op, Op::Close) {
                Outcome::Ambiguous
            } else {
                Outcome::Confirmed
            };
            finishes.insert((at + 25, id), result);
            eviction(&mut evictions, at, "SELECT", "PENDING", id, &e);
            let s = e.stats();
            record(&mut events, at, &format!("Evict_{id}"), &e, s, ns);
        }
        e.verify().unwrap();
        let s = e.stats();
        let next = e.pressure();
        if next != pressure && next == Pressure::Critical && s.retained + s.evicting > 0 {
            critical_start = Some(at);
        }
        pressure = next;
        for (max, value) in maxima.iter_mut().zip([
            s.committed,
            s.occupied,
            s.retired,
            s.retained,
            s.evicting,
            s.quarantined,
            s.external,
            s.largest,
            s.active_records as u64,
            s.terminal_records as u64,
            s.pending,
            s.padding,
            s.dedicated,
        ]) {
            *max = (*max).max(value);
        }
        area.sample(at, s);
        record(
            &mut events,
            at,
            &format!("{op:?}").replace(',', ";"),
            &e,
            s,
            *cpu.last().unwrap_or(&0),
        );
    }
    assert!(finishes.is_empty());
    let s = e.stats();
    let counts = e.counts();
    if name != "V5" {
        assert_eq!(
            (s.committed, s.resources, s.pending, s.unreconciled),
            (0, 0, 0, 0)
        );
    } else {
        assert!(s.quarantined > 0 && s.resources > 0);
    }
    if let Some(t) = closing_at {
        close_ms = area.last - t;
    }
    cpu.sort_unstable();
    maintenance_cpu.sort_unstable();
    let pct = |v: &[u64], p: usize| v[(v.len() * p).div_ceil(100) - 1];
    print!(
        "{label},{name},{size},{workers},{seg},{mode:?},{},{},{},{},{},{},{},{},{},{},{},{}",
        counts.alloc,
        counts.free,
        counts.hit,
        admitted,
        rejected,
        counts.thrash,
        counts.transitions,
        drain,
        close_ms,
        area.last,
        area.committed,
        area.retained
    );
    for n in maxima {
        print!(",{n}");
    }
    print!(
        ",{},{},{},{},{},{},{}",
        s.resources,
        s.committed,
        s.unreconciled,
        pct(&cpu, 50),
        pct(&cpu, 95),
        pct(&cpu, 99),
        pct(&maintenance_cpu, 95)
    );
    println!(
        ",{},{},{},{},{},{},{}",
        counts.purged,
        counts.records_peak,
        counts.replacements,
        counts.episodes,
        counts.close_evictions,
        cpu.last().unwrap(),
        e.diagnostics_len()
    );
}
fn record(
    out: &mut impl Write,
    t: u64,
    op: &str,
    e: &Engine,
    s: pool_retention_refined::Stats,
    ns: u64,
) {
    let values = [
        e.quota(),
        e.target(),
        e.excess(),
        s.committed,
        s.payload,
        s.padding,
        s.occupied,
        s.retired,
        s.free,
        s.retained,
        s.evicting,
        s.quarantined,
        s.pending,
        s.unreconciled,
        s.dedicated,
        s.external,
        s.largest,
        s.retained_parents as u64,
        s.evicting_parents as u64,
        s.quarantined_parents as u64,
        s.active_records as u64,
        s.terminal_records as u64,
        ns,
    ];
    write!(out, "{t},{op},{:?}", e.pressure()).unwrap();
    for value in values {
        write!(out, ",{value}").unwrap();
    }
    writeln!(out).unwrap();
}
fn key_for(f: u64) -> Evidence {
    Evidence {
        owner: 1,
        generation: 1,
        queue: 0,
        batch: f,
        fence: f,
    }
}
fn eviction(out: &mut impl Write, t: u64, stage: &str, outcome: &str, id: u64, e: &Engine) {
    let d = e.decision(id).expect("eviction evidence");
    let s = e.stats();
    writeln!(out,"{t},{stage},{outcome},{id},{:?},{},{},{},{},{},{},{},{},{},{},{},{},{},{:?},{},{},{},{},{},{},{},{},{:?},{},{},{},{},{}",
        d.key.class,d.key.size,d.key.kind,d.key.heap,d.primary,d.applicable,d.base,d.dynamic,d.working,d.heat,
        d.backoff,d.age,d.min,d.ttl,d.pressure,d.margin,d.quota,d.target,d.retained,d.evicting,d.debt,d.protected,d.competing_classes,
        e.pressure(),e.margin().unwrap_or(0),s.retained,s.evicting,s.unreconciled,d.weight).unwrap();
}
fn parse(path: &Path) -> Trace {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let (t, op) = line.split_once(' ').unwrap();
            let t = t.parse().unwrap();
            let mut parts = op.split(['(', ')', ',', ' ']).filter(|s| !s.is_empty());
            let name = parts.next().unwrap();
            let class = |s: &str| match s {
                "Dynamic" => Class::Dynamic,
                "Persistent" => Class::Persistent,
                "Transient" => Class::Transient,
                _ => panic!("bad class"),
            };
            let mut next = || parts.next().unwrap();
            let n = |v: &str| v.parse::<u64>().unwrap();
            let op = match name {
                "Telemetry" => Op::Telemetry(n(next()), n(next()), n(next())),
                "Tick" => Op::Tick,
                "Ask" => Op::Ask(n(next()), n(next()), class(next()), next().parse().unwrap()),
                "Retire" => Op::Retire(n(next()), n(next())),
                "Done" => Op::Done(n(next())),
                "Destroy" => Op::Destroy(n(next())),
                "Quarantine" => Op::Quarantine(n(next())),
                "Close" => Op::Close,
                "Invalid" => Op::Invalid(n(next()), n(next())),
                _ => panic!("bad operation"),
            };
            assert!(parts.next().is_none());
            (t, op)
        })
        .collect()
}
fn main() {
    let a: Vec<_> = env::args().collect();
    assert_eq!(a.len(), 4);
    let p = Path::new(&a[1]);
    let history = Path::new(&a[2]);
    let cases = match a[3].as_str() {
        "development" => vec![
            ("T1", 16, 1, true),
            ("T2", 4, 2, true),
            ("T2", 16, 4, true),
            ("T3", 64, 1, true),
            ("T4", 64, 1, false),
            ("T4", 64, 1, true),
        ],
        "validation" => vec![
            ("V1", 4, 2, true),
            ("V2", 16, 4, true),
            ("V3", 16, 4, true),
            ("V4", 64, 1, false),
            ("V4", 64, 1, true),
            ("V5", 16, 2, true),
        ],
        _ => panic!("invalid set"),
    };
    println!(
        "run,trace,parent_mib,workers,segregated,policy,alloc,free,hit,admitted,rejected,thrash,pressure_changes,critical_drain_ms,close_window_ms,virtual_ms,committed_byte_ms,retained_byte_ms,committed_peak,occupied_peak,retired_peak,retained_peak,evicting_peak,quarantined_peak,external_peak,largest,active_record_peak,terminal_record_peak,pending_peak,padding_peak,dedicated_peak,final_resources,final_committed,final_debt,operation_p50_ns,operation_p95_ns,operation_p99_ns,maintenance_p95_ns,purged,total_record_peak,replacements,episodes,close_evictions,operation_max_ns,diagnostics"
    );
    for (name, size, w, seg) in cases {
        let filename = format!("{name}-{size}-{w}-{seg}.trace");
        let path = p.join(&filename);
        if a[3] == "development" {
            std::fs::copy(history.join(filename), &path).unwrap();
        } else {
            let data = trace(name, size * MIB, w);
            let mut f = BufWriter::new(File::create(&path).unwrap());
            for (t, op) in data {
                writeln!(f, "{t} {op:?}").unwrap();
            }
        }
        let ops = parse(&path);
        for mode in [
            Strategy::Immediate,
            Strategy::Fixed,
            Strategy::Adaptive,
            Strategy::WorkingSet,
        ] {
            profile(p, name, size, w, seg, mode, &ops);
        }
    }
}
