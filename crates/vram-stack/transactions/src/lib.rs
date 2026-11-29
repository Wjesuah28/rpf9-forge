#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use vram_reservations::{MIB, Manager, Pending, Phase, Request, Snapshot};

pub const BLOCK: u64 = 256 * MIB;
pub type Result<T> = std::result::Result<T, String>;
pub fn ensure(ok: bool, reason: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(reason.to_owned()) }
}
pub fn stamp() -> u128 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos()
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Prep,
    Sample,
    Alloc,
    Free,
}
impl Op {
    pub fn label(self) -> &'static str {
        match self {
            Self::Prep => "PREP",
            Self::Sample => "SAMPLE",
            Self::Alloc => "ALLOC",
            Self::Free => "FREE",
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Command {
    pub seq: u64,
    pub op: Op,
    pub rid: u64,
    pub ticket: u64,
    pub bytes: u64,
    pub charge: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct Reply {
    pub denied: bool,
    pub value: u64,
    pub live: u64,
    pub words: u64,
    pub budget: u64,
    pub local: u64,
    pub global: u64,
    pub temp: u64,
    pub ac: u64,
    pub service_ns: u64,
}
pub trait Backend {
    fn exchange(&mut self, c: Command) -> Result<Reply>;
    /// Independent destruction evidence for every buffer in this owner session.
    fn shutdown(&mut self) -> Result<()>;
}
struct Item {
    ticket: u64,
    bytes: u64,
    guard: Pending,
}
struct Book {
    manager: Manager,
    items: BTreeMap<u64, Item>,
    requirements: BTreeMap<u64, u64>,
    frozen: bool,
    limit: u64,
    next: u64,
    admitted: u64,
    rejected: u64,
}
#[derive(Clone)]
pub struct Desk(Arc<Mutex<Book>>);
impl Desk {
    fn with<T>(&self, f: impl FnOnce(&mut Book) -> Result<T>) -> Result<T> {
        let mut b = self.0.lock().map_err(|_| "custody lock poisoned")?;
        f(&mut b)
    }
    pub fn admit(&self, rid: u64, bytes: u64) -> Result<()> {
        let start = Instant::now();
        let mut b = self.0.lock().map_err(|_| "custody lock poisoned")?;
        let wait = start.elapsed().as_nanos();
        let result = (|| {
            ensure(
                !b.frozen && rid > 0 && rid <= b.limit && !b.items.contains_key(&rid),
                "admissions closed or duplicate resource",
            )?;
            ensure(
                (BLOCK..=b.limit * BLOCK).contains(&bytes),
                "invalid requirement",
            )?;
            ensure(
                b.requirements.get(&rid) == Some(&bytes),
                "size or resource differs from PREP",
            )?;
            let status = b.manager.status().map_err(|e| format!("{e:?}"))?;
            ensure(
                bytes
                    <= (b.limit * BLOCK)
                        .saturating_sub(status.pending_bytes + status.confirmed_bytes),
                "pilot logical cap",
            )?;
            let ticket = b.next.checked_add(1).ok_or("ticket overflow")?;
            let guard = b
                .manager
                .reserve(Request::Essential, bytes)
                .map_err(|e| format!("{e:?}"))?;
            println!(
                "{} event=PENDING rid={rid} ticket={ticket} reservation={:?} bytes={bytes}",
                stamp(),
                guard.id()
            );
            b.items.insert(
                rid,
                Item {
                    ticket,
                    bytes,
                    guard,
                },
            );
            b.next = ticket;
            Ok(())
        })();
        if result.is_ok() {
            b.admitted += 1;
        } else {
            b.rejected += 1;
        }
        println!(
            "{} event=ADMISSION rid={rid} ok={} custody_mutex_ns={wait} admission_ns={}",
            stamp(),
            result.is_ok(),
            start.elapsed().as_nanos()
        );
        result
    }
    fn ticket(&self, rid: u64, phase: Phase) -> Result<(u64, u64, u64)> {
        self.with(|b| {
            ensure(!b.frozen, "session frozen")?;
            let i = b.items.get(&rid).ok_or("unknown resource")?;
            ensure(
                b.manager.phase(i.guard.id()) == Ok(phase),
                "unexpected reservation phase",
            )?;
            let s = b.manager.status().map_err(|e| format!("{e:?}"))?;
            if phase == Phase::Pending {
                s.remaining_bytes.map_err(|e| format!("{e:?}"))?;
                ensure(
                    s.last_shortfall
                        .is_none_or(|d| Some(d.generation) != s.last_generation),
                    "budget cut",
                )?;
            }
            Ok((i.ticket, i.bytes, s.pending_bytes + s.confirmed_bytes))
        })
    }
    fn publish(&self, s: Snapshot) -> Result<()> {
        self.with(|b| b.manager.publish(s, &[]).map_err(|e| format!("{e:?}")))
    }
    fn transition(&self, rid: u64, target: Phase) -> Result<()> {
        self.with(|b| {
            let i = b.items.get(&rid).ok_or("unknown resource")?;
            let id = i.guard.id();
            match target {
                Phase::Confirmed => b.manager.confirm(id),
                Phase::Released => b.manager.release(id),
                Phase::Cancelled => b.manager.cancel(id),
                Phase::Pending => return Err("invalid target".into()),
            }
            .map_err(|e| format!("{e:?}"))?;
            println!(
                "{} event={target:?} rid={rid} ticket={} bytes={}",
                stamp(),
                i.ticket,
                i.bytes
            );
            Ok(())
        })
    }
    fn freeze(&self) -> Result<()> {
        self.with(|b| {
            b.frozen = true;
            Ok(())
        })
    }
    pub fn counts(&self) -> Result<(u64, u64, u64, u64)> {
        self.with(|b| {
            let s = b.manager.status().map_err(|e| format!("{e:?}"))?;
            Ok((s.pending_bytes, s.confirmed_bytes, b.admitted, b.rejected))
        })
    }
}
pub struct Coordinator<B: Backend> {
    pub desk: Desk,
    backend: B,
    seq: u64,
    active: BTreeMap<u64, u64>,
    closed: bool,
}
impl<B: Backend> Coordinator<B> {
    pub fn new(backend: B, limit: u64) -> Result<Self> {
        ensure([1, 2, 4].contains(&limit), "bad worker limit")?;
        Ok(Self {
            desk: Desk(Arc::new(Mutex::new(Book {
                manager: Manager::new().map_err(|e| format!("{e:?}"))?,
                items: BTreeMap::new(),
                requirements: BTreeMap::new(),
                next: 100,
                frozen: false,
                limit,
                admitted: 0,
                rejected: 0,
            }))),
            backend,
            seq: 0,
            active: BTreeMap::new(),
            closed: false,
        })
    }
    fn wire(&mut self, op: Op, rid: u64, ticket: u64, bytes: u64, charge: u64) -> Result<Reply> {
        self.desk.with(|b| ensure(!b.frozen, "session frozen"))?;
        self.seq = self.seq.checked_add(1).ok_or("sequence exhausted")?;
        let c = Command {
            seq: self.seq,
            op,
            rid,
            ticket,
            bytes,
            charge,
        };
        let before = Instant::now();
        let result = (|| {
            let r = self.backend.exchange(c)?;
            let elapsed = before.elapsed();
            let physical: u64 = self.active.values().sum();
            let expected = match op {
                Op::Alloc if !r.denied => physical.checked_add(bytes),
                Op::Free => physical.checked_sub(bytes),
                _ => Some(physical),
            };
            ensure(expected == Some(r.live), "physical ledger mismatch")?;
            ensure(!r.denied || op == Op::Alloc, "unexpected denial")?;
            let value_ok = match op {
                Op::Prep => r.value >= BLOCK,
                Op::Sample => r.value == 0,
                Op::Alloc if r.denied => r.value == 0,
                _ => r.value == bytes,
            };
            ensure(
                value_ok && (r.words == 0 || (op == Op::Alloc && !r.denied && r.words == 3)),
                "invalid owner result",
            )?;
            ensure(
                r.ac == 1 && r.temp < 85 && r.service_ns <= elapsed.as_nanos() as u64,
                "invalid safety or service measurement",
            )?;
            let (pending, confirmed, _, _) = self.desk.counts()?;
            println!(
                "{} event=ACK seq={} op={} rid={rid} ticket={ticket} denied={} value={} physical={} pending={pending} confirmed={confirmed} budget={} local={} global={} temp={} words={} service_ns={} ipc_rtt_ns={}",
                stamp(),
                c.seq,
                op.label(),
                r.denied,
                r.value,
                r.live,
                r.budget,
                r.local,
                r.global,
                r.temp,
                r.words,
                r.service_ns,
                elapsed.as_nanos()
            );
            ensure(
                r.live <= pending + confirmed,
                "physical bytes exceed charges",
            )?;
            // Request start precedes capture on the other side of the pipe.
            // This bounds age conservatively without comparing different clock origins.
            self.desk.publish(Snapshot {
                generation: c.seq,
                captured_at: before,
                budget_bytes: r.budget,
                local_used_bytes: r.local,
                global_used_bytes: r.global,
            })?;
            Ok(r)
        })();
        if result.is_err() {
            self.desk.freeze()?;
        }
        result
    }
    pub fn prepare(&mut self, rid: u64) -> Result<u64> {
        let size = self.wire(Op::Prep, rid, 0, 0, 0)?.value;
        self.desk.with(|book| {
            ensure(
                !book.requirements.contains_key(&rid),
                "duplicate preparation",
            )?;
            book.requirements.insert(rid, size);
            Ok(size)
        })
    }
    pub fn sample(&mut self) -> Result<()> {
        self.wire(Op::Sample, 0, 0, 0, 0).map(|_| ())
    }
    /// The actor is the only owner of backend commands. Workers only submit admission requests.
    fn allocate_pending(&mut self, rid: u64) -> Result<()> {
        ensure(
            !self.active.contains_key(&rid),
            "resource already allocated",
        )?;
        self.sample()?;
        let (ticket, bytes, charge) = self.desk.ticket(rid, Phase::Pending)?;
        let reply = self.wire(Op::Alloc, rid, ticket, bytes, charge)?;
        if reply.denied {
            self.desk.transition(rid, Phase::Cancelled)?;
            return Err("owner declined before allocation".into());
        }
        self.active.insert(rid, bytes);
        Ok(())
    }
    pub fn allocate(&mut self, rid: u64) -> Result<()> {
        self.allocate_with(rid, |desk, rid| desk.transition(rid, Phase::Confirmed))
    }
    fn allocate_with(
        &mut self,
        rid: u64,
        confirm: impl FnOnce(&Desk, u64) -> Result<()>,
    ) -> Result<()> {
        let result = self
            .allocate_pending(rid)
            .and_then(|()| confirm(&self.desk, rid));
        if result.is_err() {
            self.desk.freeze()?;
        }
        result
    }
    pub fn release(&mut self, rid: u64) -> Result<()> {
        ensure(self.active.contains_key(&rid), "resource not active")?;
        let (token, bytes, charge) = self.desk.ticket(rid, Phase::Confirmed)?;
        self.wire(Op::Free, rid, token, bytes, charge)?;
        self.active.remove(&rid);
        let result = self.desk.transition(rid, Phase::Released);
        if result.is_err() {
            self.desk.freeze()?;
        }
        result
    }
    /// Closing the command stream requests explicit owner cleanup. Only a verified
    /// receipt permits accounting cleanup, even after an ambiguous ALLOC or FREE.
    pub fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.desk.freeze()?;
        self.backend.shutdown()?;
        self.active.clear();
        self.desk.with(|b| {
            for (&rid, i) in &b.items {
                let id = i.guard.id();
                let phase = b.manager.phase(id).map_err(|e| format!("{e:?}"))?;
                match phase {
                    Phase::Pending => b.manager.cancel(id),
                    Phase::Confirmed => b.manager.release(id),
                    _ => continue,
                }
                .map_err(|e| format!("{e:?}"))?;
                println!(
                    "{} event=RECOVER rid={rid} ticket={} from={phase:?}",
                    stamp(),
                    i.ticket
                );
            }
            Ok(())
        })?;
        let (p, c, a, r) = self.desk.counts()?;
        ensure(p == 0 && c == 0, "residual logical charge")?;
        self.closed = true;
        println!(
            "{} event=CLOSED pending={p} confirmed={c} physical=0 admitted={a} rejected={r}",
            stamp()
        );
        Ok(())
    }
}
impl<B: Backend> Drop for Coordinator<B> {
    fn drop(&mut self) {
        if !self.closed
            && let Err(e) = self.close()
        {
            eprintln!(
                "{} QUARANTINE cleanup unverified: {e}; retaining frozen ledger",
                stamp()
            );
            // Deliberately preserve the handles for the lifetime of this process.
            std::mem::forget(self.desk.clone());
        }
    }
}

#[cfg(test)]
mod tests;
