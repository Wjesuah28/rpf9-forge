#![forbid(unsafe_code)]
mod ac;
mod ipc;
mod ledger;
mod recovery;
mod sampling;
mod session;
mod telemetry;
#[cfg(test)]
mod tests;
mod trace;

use ipc::{Flight, Owner, Stage};
use memory_pool::{AllocationId, Fit, Pool};
use physical_pools::{Result, err, require};
use pool_retention_refined::{
    Class, Config, Engine, Evidence, Key, MIB, Outcome, RequestResult, State,
};
use sampling::Sampler;
use std::{collections::BTreeMap, path::Path, time::Instant};
use vram_policy::Sample;

const CAP: u64 = 256 * MIB;
struct Spec {
    size: u64,
    align: u64,
    kind: u8,
    heap: u8,
    required: bool,
}
struct Memory {
    size: u64,
    heap: u8,
    pool: Option<Pool>,
    tracked: bool,
}
struct Buffer {
    parent: u64,
    slot: Option<AllocationId>,
    nominal: u64,
}
struct Run {
    owner: Owner,
    sampler: Sampler,
    stopped: bool,
    gate: Flight,
    engine: Engine,
    memory: BTreeMap<u64, Memory>,
    buffers: BTreeMap<u64, Buffer>,
    now: u64,
    generation: u64,
    batch: u64,
    size: u64,
    policy: StrategyArgs,
    staging_bytes: u64,
    synthetic_global: u64,
    stage_bound: bool,
    r001: bool,
    clock: Instant,
}
#[derive(Clone, Copy)]
struct StrategyArgs {
    mode: pool_retention_refined::Strategy,
    pilot: bool,
}

impl Run {
    fn mark(&self, event: &str, args: impl std::fmt::Display) {
        println!(
            "{} {} {event} {args}",
            self.clock.elapsed().as_nanos(),
            self.now
        );
    }
    fn charge(&self) -> u64 {
        self.memory.values().map(|m| m.size).sum()
    }
    fn at(&mut self, t: u64) -> Result<()> {
        self.engine.time(t).map_err(err)?;
        self.now = t;
        Ok(())
    }
    fn snapshot(&mut self) -> Result<()> {
        let s = self.sampler.read(&mut self.owner, true)?;
        let sampling::Snapshot {
            seq,
            budget,
            local,
            nonlocal,
            global,
            temp,
            live,
        } = s;
        require(
            live == self.charge() && live <= CAP,
            "physical ledger mismatch",
        )?;
        self.mark("FRESH_CAPTURE", seq);
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("generation overflow")?;
        self.engine
            .snapshot(
                self.generation,
                self.now,
                Sample {
                    budget_mib: budget / MIB,
                    usage_mib: local.div_ceil(MIB),
                    global_mib: global.div_ceil(MIB).max(self.synthetic_global),
                    pending_mib: self.staging_bytes.div_ceil(MIB),
                },
            )
            .map_err(err)?;
        self.mark(
            "SAMPLE",
            format_args!(
                "{budget} {local} {nonlocal} {global} {temp} {live} {}",
                self.synthetic_global
            ),
        );
        self.stats()
    }
    fn stats(&self) -> Result<()> {
        self.engine.verify().map_err(err)?;
        let s = self.engine.stats();
        let (mut occupied, mut free, mut outside, mut largest) = (0, 0, 0, 0);
        for (&id, m) in self.memory.iter().filter(|(_, m)| m.tracked) {
            if let Some(pool) = &m.pool {
                pool.verify().map_err(err)?;
                let p = pool.stats();
                occupied += p.occupied;
                free += p.available;
                outside += p.external;
                largest = largest.max(p.largest);
            } else if self.buffers.values().any(|b| b.parent == id) {
                occupied += m.size;
            } else {
                free += m.size;
            }
        }
        require(
            (occupied, free, outside, largest) == (s.occupied, s.free, s.external, s.largest),
            "physical mirror and policy partition differ",
        )?;
        require(
            s.committed + self.staging_bytes == self.charge(),
            "parent charge mismatch",
        )?;
        let useful: u64 = self.buffers.values().map(|b| b.nominal).sum();
        require(useful <= s.occupied, "payload exceeds occupancy")?;
        self.mark(
            "STATE",
            format_args!(
                "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {:?}",
                self.charge(),
                useful,
                s.occupied,
                s.occupied - useful,
                s.retired,
                s.retained,
                s.evicting,
                s.quarantined,
                s.unreconciled,
                s.external,
                s.largest,
                self.engine.records_len(),
                s.terminal_records,
                self.engine.counts().purged,
                self.engine.quota(),
                self.engine.margin().unwrap_or(0),
                self.engine.pressure()
            ),
        );
        Ok(())
    }
    fn admission(&mut self) -> Result<()> {
        if self.stopped {
            self.mark("BLOCKED_EXPOSURE", "simulated restriction");
            return Err("sealed admission".into());
        }
        let s = self.sampler.read(&mut self.owner, false)?;
        self.mark("ADMISSION_SAMPLE", s.seq);
        Ok(())
    }
    fn prepare(&mut self, id: u64, nominal: u64) -> Result<Spec> {
        self.admission()?;
        let fields = self
            .owner
            .command("PREP", [id, nominal, 0x852c0000 + id, 0, 0], "REQ")?;
        let &[rid, size, align, bits, kind, heap, required, preferred] = fields.as_slice() else {
            return Err("bad REQ".into());
        };
        require(
            rid == id
                && size >= nominal
                && align.is_power_of_two()
                && kind < 32
                && heap < 16
                && bits <= u64::from(u32::MAX)
                && bits & (1 << kind) != 0
                && required <= 1
                && preferred <= 1,
            "invalid memory requirements",
        )?;
        self.mark(
            "REQUIRE",
            format_args!(
                "{id} {nominal} {size} {align} {bits} {kind} {heap} {required} {preferred}"
            ),
        );
        Ok(Spec {
            size,
            align,
            kind: kind as u8,
            heap: heap as u8,
            required: required == 1,
        })
    }
    fn alloc(
        &mut self,
        id: u64,
        size: u64,
        s: &Spec,
        binding: u64,
        pool: Option<Pool>,
    ) -> Result<()> {
        self.admission()?;
        require(
            size <= CAP - self.charge() && !self.memory.contains_key(&id),
            "physical cap or duplicate id",
        )?;
        self.memory.insert(
            id,
            Memory {
                size,
                heap: s.heap,
                pool,
                tracked: id != 1,
            },
        );
        self.mark("RESERVE", format_args!("{id} {size} {}", s.heap));
        let total = self.charge();
        require(
            self.owner.command(
                "ALLOC",
                [id, size, u64::from(s.kind), binding, total],
                "ALLOC",
            )? == [id],
            "allocation receipt",
        )?;
        Ok(())
    }
    fn bind(&mut self, r: u64, m: u64, off: u64, n: u64) -> Result<()> {
        require(
            self.owner.command("BIND", [r, m, off, n, 0], "BIND")? == [r],
            "binding receipt",
        )?;
        self.mark("BOUND", format_args!("{r} {m} {off} {n}"));
        Ok(())
    }
    fn init(&mut self, bytes: u64) -> Result<()> {
        let s = self.prepare(0, bytes)?;
        self.alloc(1, s.size, &s, 1, None)?;
        self.staging_bytes = s.size;
        self.bind(0, 1, 0, bytes)?;
        self.stage_bound = true;
        self.stats()
    }
    fn add(&mut self, r: u64, nominal: u64) -> Result<()> {
        let s = self.prepare(r, nominal)?;
        let time = Instant::now();
        let start = self.engine.counts().hit;
        let route = self
            .engine
            .request(
                r,
                Key {
                    size: self.size,
                    kind: s.kind,
                    heap: s.heap,
                    class: Class::Dynamic,
                },
                s.size,
                s.align,
                s.required,
            )
            .map_err(err)?;
        self.mark("PLACE", format_args!("{r} {}", time.elapsed().as_nanos()));
        let parent = self
            .engine
            .parent_of(r)
            .ok_or("missing parent")?
            .checked_add(1)
            .ok_or("id overflow")?;
        if let RequestResult::Allocate(id) = route {
            let (bytes, pool) = if s.required {
                (s.size, None)
            } else {
                (
                    self.size,
                    Some(Pool::new(Fit::Best, self.size, 1, 256).map_err(err)?),
                )
            };
            self.alloc(parent, bytes, &s, if s.required { r + 1 } else { 0 }, pool)?;
            self.engine
                .allocation(id, Outcome::Confirmed)
                .map_err(err)?;
            self.mark("PARENT_ALLOC", format_args!("{parent} {bytes} {}", s.heap));
        }
        let m = self.memory.get_mut(&parent).ok_or("owner parent unknown")?;
        require(
            m.heap == s.heap && m.tracked && (s.required == m.pool.is_none()),
            "incompatible parent",
        )?;
        let (offset, slot) = if let Some(p) = &mut m.pool {
            let a = p.allocate(s.size, s.align).map_err(err)?;
            require(
                a.offset.is_multiple_of(s.align) && a.occupied >= s.size,
                "bad placement",
            )?;
            (a.offset, Some(a.id))
        } else {
            (0, None)
        };
        self.bind(r, parent, offset, nominal)?;
        self.buffers.insert(
            r,
            Buffer {
                parent,
                slot,
                nominal,
            },
        );
        if self.engine.counts().hit > start {
            self.mark("REUSED", format_args!("{parent} {r} {offset}"));
        }
        self.stats()
    }
    fn check_zero(&mut self, allowed: bool) -> Result<()> {
        require(
            self.owner.command("CAN_DESTROY", [0; 5], "CAN_DESTROY")? == [0, u64::from(allowed)],
            "R-001 gate",
        )?;
        self.mark("R001", if allowed { "ALLOW" } else { "DENY" });
        Ok(())
    }
    fn batch(&mut self, id: u64, fill: bool, retire: bool) -> Result<()> {
        self.admission()?;
        require(
            self.buffers.contains_key(&id) && self.stage_bound,
            "unknown batch bindings",
        )?;
        self.batch = self.batch.checked_add(1).ok_or("batch overflow")?;
        let k = Evidence {
            owner: self.owner.owner,
            generation: self.owner.generation,
            queue: 0,
            batch: self.batch,
            fence: self.batch,
        };
        self.mark(
            "PREPARED",
            format_args!("{} {id} {}", k.batch, u8::from(retire)),
        );
        let stage = self.owner.dispatch(
            &mut self.gate,
            k,
            [k.batch, id, u64::from(fill), k.fence, self.synthetic_global],
        )?;
        if stage == Stage::CancelledUnsubmitted {
            self.stopped = true;
            return Err("authorized cancellation of unsent batch".into());
        }
        let key = k;
        self.mark("SENT", format_args!("{} {id}", key.batch));
        if retire {
            // The transport and ledger protected all bindings during the RPC. The
            // sealed policy engine cannot cancel a provisional dependency and
            // receives only the committed SENT transition, before any new action.
            self.engine.prepare_batch(key, &[id]).map_err(err)?;
            self.engine.sent(key).map_err(err)?;
            require(self.engine.destroyed(id).is_err(), "unsafe early recovery")?;
            let s = self.engine.stats();
            self.mark("RETIRED", format_args!("{id} {}", s.retired));
        }
        if self.policy.pilot && retire && id == 5 {
            require(
                self.owner.command("STOP", [0; 5], "STOP")? == [1],
                "stop receipt",
            )?;
            self.stopped = true;
            require(
                self.admission().is_err(),
                "restricted admission unexpectedly passed",
            )?;
            require(
                self.owner.command("CHECK", [0; 5], "CHECK")? == [0],
                "native exposure unexpectedly permitted",
            )?;
            self.mark("RESTRICTION_AFTER_SENT", k.batch);
        }
        if self.policy.pilot && !self.r001 {
            self.check_zero(false)?;
        }
        let r = self
            .owner
            .evidence("WAIT", [k.batch, 0, 0, 0, 0], Stage::Done, k)?;
        let key = self.gate.accept(r)?;
        if retire {
            self.engine.observe_completion(key).map_err(err)?;
        }
        self.mark("DONE", format_args!("{} {id}", key.batch));
        if self.policy.pilot && !self.r001 {
            self.check_zero(false)?;
        }
        let r = self
            .owner
            .evidence("CONSUME", [k.batch, 0, 0, 0, 0], Stage::Consumed, k)?;
        self.gate.accept(r)?;
        if self.policy.pilot && !self.r001 {
            self.check_zero(true)?;
            self.r001 = true;
        }
        if retire {
            self.owner.ack("DESTROY", id)?;
            self.engine.destroyed(id).map_err(err)?;
            let b = self.buffers.remove(&id).ok_or("missing binding")?;
            if let Some(slot) = b.slot {
                self.memory
                    .get_mut(&b.parent)
                    .ok_or("missing memory")?
                    .pool
                    .as_mut()
                    .ok_or("missing pool")?
                    .free(slot)
                    .map_err(err)?;
            }
            self.mark("DESTROYED", id);
            self.stats()?;
        }
        Ok(())
    }
    fn presend_pilot(&mut self) -> Result<()> {
        const BYTES: u64 = 65536;
        self.at(0)?;
        self.snapshot()?;
        require(
            self.owner.command("OPEN_DEVICE", [0; 5], "OPEN_DEVICE")? == [1],
            "missing device authorization receipt",
        )?;
        self.init(BYTES)?;
        self.add(1, BYTES)?;
        let staging = self.staging_bytes;
        require(
            self.charge() == self.size + staging
                && self.memory.get(&2).is_some_and(|m| m.pool.is_some())
                && self.owner.ledger.remaining() == (2, 2),
            "pilot expects one 4 MiB parent and readback memory",
        )?;
        self.admission()?;
        let k = Evidence {
            owner: self.owner.owner,
            generation: self.owner.generation,
            queue: 0,
            batch: 1,
            fence: 1,
        };
        self.mark(
            "PRESEND_PREPARED",
            format_args!(
                "{} {} {} {} {}",
                k.owner, k.generation, k.queue, k.batch, k.fence
            ),
        );
        let outcome = self.owner.dispatch(&mut self.gate, k, [1, 1, 1, 1, 0])?;
        require(
            outcome == Stage::CancelledUnsubmitted
                && self.owner.injected_cancel == Some(1)
                && self.gate.idle()
                && self.owner.ledger.idle()
                && self.owner.ledger.sent == 0,
            "target did not prove deterministic second-gate cancellation",
        )?;
        self.stopped = true;
        let charge = self.charge();
        self.owner.drain(|owner| {
            require(owner.ledger.debt == charge, "incomplete release accounting")?;
            println!("PRESEND_PENDING_DEBT {charge}");
            let snapshot = self.sampler.read(owner, true)?;
            require(
                snapshot.live == 0 && owner.ledger.debt == 0,
                "unreconciled pilot release",
            )?;
            println!(
                "PRESEND_POST_RELEASE_SAMPLE {} {} {} {} {} {} {}",
                snapshot.seq,
                snapshot.live,
                snapshot.budget,
                snapshot.local,
                snapshot.nonlocal,
                snapshot.global,
                snapshot.temp
            );
            Ok(())
        })?;
        require(
            self.owner.ledger.remaining() == (0, 0) && self.owner.ledger.debt == 0,
            "pilot has residual owner accounting",
        )?;
        self.sampler.kernel.check()?;
        self.mark(
            "PRESEND_CLEAN",
            "buffers=0 parents=0 charge=0 debt=0 target=1",
        );
        // The session-only policy mirror ends here after authenticated physical
        // release and reconciliation. No synthetic completion enters the engine.
        Ok(())
    }
    fn maintenance(&mut self) -> Result<()> {
        let start = Instant::now();
        let victims = self.engine.maintenance();
        self.mark("DECISION", start.elapsed().as_nanos());
        self.stats()?;
        for id in victims {
            let m = id + 1;
            let p = self.memory.get(&m).ok_or("unknown victim")?;
            require(p.tracked, "untracked victim")?;
            require(
                self.gate.idle()
                    && !self.buffers.values().any(|b| b.parent == m)
                    && self.engine.state(id) == Some(State::Evicting),
                "unsafe victim",
            )?;
            let d = self.engine.decision(id).ok_or("missing decision")?;
            self.mark(
                "EVICT",
                format_args!(
                    "{m} {} {} {} {} {} {} {} {} {} {}",
                    d.primary,
                    d.applicable,
                    d.base,
                    d.dynamic,
                    d.working,
                    d.heat,
                    d.backoff,
                    d.margin,
                    d.evicting,
                    d.debt
                ),
            );
            self.owner.ack("FREE", m)?;
            self.engine.release(id, Outcome::Confirmed).map_err(err)?;
            self.memory.remove(&m);
            self.mark("FREE_ACK", m);
            self.stats()?;
        }
        Ok(())
    }
    fn close(&mut self) -> Result<()> {
        let start = self.clock.elapsed().as_nanos();
        let result = self.close_inner();
        let end = self.clock.elapsed().as_nanos();
        self.mark(
            "CLOSE_TOTAL",
            format_args!("{start} {end} {} {}", end - start, result.is_ok()),
        );
        result
    }
    fn close_inner(&mut self) -> Result<()> {
        require(
            self.gate.idle() && self.buffers.is_empty(),
            "incomplete lifecycle",
        )?;
        let drain_start = self.clock.elapsed().as_nanos();
        self.engine.close();
        self.mark("DRAIN_START", drain_start);
        self.maintenance()?;
        self.at(self.now + 250)?;
        self.synthetic_global = 0;
        self.snapshot()?;
        let drain_end = self.clock.elapsed().as_nanos();
        self.mark(
            "DRAIN_POLICY",
            format_args!("{drain_start} {drain_end} {}", drain_end - drain_start),
        );
        let s = self.engine.stats();
        require(
            s.committed == 0
                && s.pending == 0
                && s.unreconciled == 0
                && self.engine.records_len() == 0,
            "terminal charges remain",
        )?;
        self.check_zero(true)?;
        self.owner.ack("DESTROY", 0)?;
        self.owner.ack("FREE", 1)?;
        self.staging_bytes = 0;
        self.stage_bound = false;
        self.memory.remove(&1);
        self.at(self.now + 250)?;
        self.snapshot()?;
        require(self.memory.is_empty(), "unclean ledger")?;
        let close = self.owner.close_session()?;
        let (alloc, free, created, destroyed, bytes) =
            (close[0], close[1], close[2], close[3], close[4]);
        self.mark("AUTHORIZED_CLEAN_RECEIPT", format_args!("{close:?}"));
        self.mark("CACHE_REUSES", self.sampler.reused);
        let n = self.engine.counts();
        self.mark(
            "CLEAN",
            format_args!(
                "{alloc} {free} {created} {destroyed} {bytes} {} {} {} {} {}",
                n.hit, n.replacements, n.episodes, n.records_peak, n.purged
            ),
        );
        Ok(())
    }
    fn quarantine(&mut self) {
        for &m in self.memory.keys().filter(|&&m| m > 1) {
            if self.engine.state(m - 1) == Some(State::Evicting) {
                let _ = self.engine.release(m - 1, Outcome::Ambiguous);
            } else {
                let _ = self.engine.quarantine(m - 1);
            }
        }
        self.mark(
            "QUARANTINE",
            format_args!(
                "charged={} debt={}",
                self.charge(),
                self.engine.stats().unreconciled
            ),
        );
    }
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() == 2
        && matches!(
            args[1].as_str(),
            "--inspect-no-exposure" | "--apply-no-exposure"
        )
    {
        require(
            args[1] != "--apply-no-exposure",
            "this component cannot apply recovery",
        )?;
        return recovery::run(false);
    }
    if args.len() == 2
        && matches!(
            args[1].as_str(),
            "--check-session" | "--check-clean-session"
        )
    {
        return session::inspect(
            &session::Session::root(),
            args[1] == "--check-clean-session",
        );
    }
    if args.len() == 2 && args[1] == "--recover-verified" {
        return session::recover_verified(&session::Session::root());
    }
    if args.len() == 3 && args[1] == "--dry-run" {
        return trace::dry_run(Path::new(&args[2]));
    }
    if args.len() == 4 && args[3] == "diagnostic" {
        return diagnostic(Path::new(&args[1]), Path::new(&args[2]));
    }
    require(
        args.len() == 7,
        "usage: coordinator owner out trace A0|A|B|B2 4|16 validate|plain",
    )?;
    use pool_retention_refined::Strategy;
    let mode = match args[4].as_str() {
        "A0" => Strategy::Immediate,
        "A" => Strategy::Fixed,
        "B" => Strategy::Adaptive,
        "B2" => Strategy::WorkingSet,
        _ => return Err("bad policy".into()),
    };
    let size = match args[5].as_str() {
        "4" => 4 * MIB,
        "16" => 16 * MIB,
        _ => return Err("bad size".into()),
    };
    let label = &args[3];
    let pilot = label == "P";
    let presend = label == "P-PRESEND";
    if presend {
        require(
            size == 4 * MIB && args[4] == "B2",
            "pre-SENT pilot requires B2 and 4 MiB",
        )?;
    }
    require(
        matches!(args[6].as_str(), "validate" | "plain"),
        "unknown validation option",
    )?;
    let events = if presend {
        Vec::new()
    } else {
        trace::build(label, size)?
    };
    let out = Path::new(&args[2]);
    std::fs::create_dir(out).map_err(err)?;
    if presend {
        std::fs::write(
            out.join("input.trace"),
            "0 Tick(0)\n0 Add(1, 65536)\n0 PrepareAndCancel(1)\n0 DrainAndReconcile\n",
        )
        .map_err(err)?;
    } else {
        trace::save(&out.join("input.trace"), &events)?;
    }
    let sampler = Sampler::new()?;
    let mut owner = Owner::start(
        Path::new(&args[1]),
        out,
        args[6] == "validate",
        false,
        presend,
    )?;
    if !owner.consult()? {
        return Err("consultation closed without starting Vulkan or NVML".into());
    }
    let ready = owner.line("READY")?;
    let &[oid, generation, pid, kind, heap, _gran, max_alloc] = ready.as_slice() else {
        return Err("invalid handshake".into());
    };
    require(
        oid == owner.owner
            && pid == owner.pid()
            && generation == owner.generation
            && kind < 32
            && heap < 16
            && max_alloc >= 64,
        "owner handshake",
    )?;
    let mut engine = Engine::new(Config {
        strategy: mode,
        fit: Fit::Best,
        segregate: true,
        warm_floor: false,
        backoff: [1, 2, 4],
        max_parents: 64,
        max_records: 96,
        max_resources: 128,
    })
    .map_err(err)?;
    engine.bind_owner(oid, generation).map_err(err)?;
    let gate = Flight::new(owner.channel());
    let mut run = Run {
        owner,
        sampler,
        stopped: false,
        gate,
        engine,
        memory: BTreeMap::new(),
        buffers: BTreeMap::new(),
        now: 0,
        generation: 0,
        batch: 0,
        size,
        policy: StrategyArgs { mode, pilot },
        staging_bytes: 0,
        synthetic_global: 0,
        stage_bound: false,
        r001: false,
        clock: Instant::now(),
    };
    run.mark(
        "SESSION",
        format_args!("{oid} {generation} 0 {:?} {label}", run.policy.mode),
    );
    if presend {
        let result = run.presend_pilot();
        if let Err(ref e) = result {
            if run.owner.can_close_administrative() {
                run.owner.close_administrative(e)?;
            } else {
                run.quarantine();
                if run.owner.is_frozen()
                    && let Err(e) = run.owner.retire_after_fault(&mut run.gate)
                {
                    println!("RETIREMENT_UNCERTAIN {e}");
                }
            }
        }
        return result;
    }
    if let Err(e) = run.admission().and_then(|()| {
        require(
            run.owner.command("OPEN_DEVICE", [0; 5], "OPEN_DEVICE")? == [1],
            "missing device receipt",
        )
    }) {
        if run.owner.can_close_administrative() {
            run.owner.close_administrative(&e)?;
        }
        return Err(e);
    }
    if let Err(e) = trace::replay(&mut run, &events).and_then(|()| run.close()) {
        run.quarantine();
        println!(
            "SESSION_FAILURE prepared={} sent={} expected_live={:?}",
            run.owner.ledger.prepared,
            run.owner.ledger.sent,
            run.owner.ledger.remaining()
        );
        if run.owner.is_frozen() {
            match run.owner.retire_after_fault(&mut run.gate) {
                Ok(()) => println!("RETIREMENT_OBSERVED global session remains conservative"),
                Err(e) => println!("RETIREMENT_UNCERTAIN {e}"),
            }
        } else if run.gate.idle() && run.owner.usable {
            match run.owner.drain(|owner| {
                let captured = run.sampler.read(owner, true)?;
                require(
                    captured.live == 0,
                    "emergency reconciliation requires zero live bytes",
                )
            }) {
                Ok(()) => {
                    println!("EMERGENCY_CLEAN owner exit, releases and subsequent capture verified")
                }
                Err(e) => println!("CLEAN_INSUFFICIENT {e}"),
            }
        } else {
            println!("CLEAN_INSUFFICIENT unresolved transport or flight");
        }
        // This per-session engine is terminal. Only the durable journal, verified
        // against the transported receipts and post-release capture, permits another session.
        return Err(e);
    }
    Ok(())
}

fn diagnostic(exe: &Path, out: &Path) -> Result<()> {
    std::fs::create_dir(out).map_err(err)?;
    let mut sampler = Sampler::new()?;
    let mut owner = Owner::start(exe, out, false, true, false)?;
    if !owner.consult()? {
        return Err("consultation closed without starting Vulkan or NVML".into());
    }
    let ready = owner.line("READY")?;
    require(
        ready.len() == 7 && ready[..3] == [owner.owner, owner.generation, owner.pid()],
        "diagnostic identity",
    )?;
    for _ in 0..5 {
        let s = match sampler.read(&mut owner, true) {
            Ok(s) => s,
            Err(e) => {
                if owner.can_close_administrative() {
                    owner.close_administrative(&e)?;
                }
                return Err(e);
            }
        };
        require(s.live == 0, "diagnostic allocated memory")?;
        println!(
            "DIAGNOSTIC {} {} {} {} {}",
            s.seq, s.budget, s.local, s.global, s.temp
        );
    }
    owner.close_administrative("diagnostic complete")?;
    println!("DIAGNOSTIC_PASS");
    Ok(())
}
