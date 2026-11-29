#![forbid(unsafe_code)]
//! Logical reservations for one device and one local heap, shared by all cooperating workers.
//! Publish immutable, independently captured snapshots in generation and capture-time order.
//! Pressure (including recovery streaks) is sampled exactly once per accepted generation.
//! Admission always recomputes remaining bytes under the same lock as the ledger mutation.
//!
//! A confirmed ID remains live until the owner explicitly reports resource destruction.
//! A producer may attribute its entire charge to **both** observed counters for a specific
//! snapshot, using independent causal evidence (e.g. a synchronized per-resource ledger).
//! A heap delta, a successful allocation call, or a fence alone cannot supply this evidence.
//! With aggregate-only telemetry pass an empty slice. Credits expire on the next generation;
//! uncertainty can temporarily charge an allocation twice. Released credited bytes remain
//! in the observed usage until a fresh read. Never credit a pending or later confirmation.
//! Budget rounds down to whole MiB and both observed usages round up separately.
//! Reservation charges and essential requests stay byte-exact. For optional admission,
//! round available bytes down and request bytes up before applying the original policy.
//! A fresh generation computes pressure with the aggregate logical charge rounded up.
//! All owners for a device must share this manager and keep it alive throughout resource use.
//! Terminal records are retained for lifecycle diagnostics for this finite laboratory run.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vram_policy::{Decision, Headroom, PHYSICAL_MIB, Policy, Pressure, Sample};

pub const MIB: u64 = 1 << 20;
pub const DEFAULT_TTL: Duration = Duration::from_millis(500);
pub const DEFAULT_MAX_TERMINAL_RECORDS: usize = 4096;

pub const fn bytes_to_mib_floor(bytes: u64) -> u64 {
    bytes / MIB
}
pub const fn bytes_to_mib_ceil(bytes: u64) -> u64 {
    bytes.div_ceil(MIB)
}
pub const fn mib_to_bytes(mib: u64) -> Option<u64> {
    mib.checked_mul(MIB)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub generation: u64,
    pub captured_at: Instant,
    pub budget_bytes: u64,
    pub local_used_bytes: u64,
    pub global_used_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Essential,
    Optional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReservationId {
    manager: u64,
    serial: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pending,
    Confirmed,
    Cancelled,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Poisoned,
    Overflow,
    ZeroSize,
    NoTelemetry,
    InvalidTelemetry,
    Expired,
    OutOfOrder,
    InvalidAttribution,
    InsufficientMargin,
    OptionalDenied,
    UnknownId,
    InvalidState(Phase),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortfall {
    pub generation: u64,
    pub captured_at: Instant,
    pub charged_bytes: u64,
    pub budget_margin_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Status {
    pub last_generation: Option<u64>,
    pub pending_bytes: u64,
    pub confirmed_bytes: u64,
    pub credited_bytes: u64,
    /// Only present when admission has fresh, valid telemetry.
    pub remaining_bytes: Result<u64, Error>,
    pub pressure: Result<Pressure, Error>,
    pub last_shortfall: Option<Shortfall>,
}

#[derive(Debug)]
struct Entry {
    bytes: u64,
    phase: Phase,
    confirmed_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct Observation {
    sampled: Snapshot,
    headroom: Headroom,
    pressure: Pressure,
}

#[derive(Debug)]
struct Ledger {
    manager: u64,
    last_id: u64,
    ttl: Duration,
    max_terminal_records: usize,
    terminal_order: VecDeque<ReservationId>,
    last_generation: Option<u64>,
    last_capture: Option<Instant>,
    observation: Result<Observation, Error>,
    policy: Policy,
    entries: BTreeMap<ReservationId, Entry>,
    pending: u64,
    confirmed: u64,
    credits: BTreeSet<ReservationId>,
    credited: u64,
    last_shortfall: Option<Shortfall>,
}

impl Ledger {
    fn charge(&self) -> u64 {
        self.pending + (self.confirmed - self.credited)
    }

    fn fresh(&self, now: Instant) -> Result<Observation, Error> {
        let obs = self.observation?;
        if now.duration_since(obs.sampled.captured_at) > self.ttl {
            return Err(Error::Expired);
        }
        Ok(obs)
    }

    fn remaining(&self, obs: Observation) -> u64 {
        (obs.headroom.effective_mib * MIB).saturating_sub(self.charge())
    }

    fn invalidate(&mut self, error: Error) -> Error {
        self.observation = Err(error);
        self.credits.clear();
        self.credited = 0;
        self.policy = Policy::default();
        error
    }

    fn publish(
        &mut self,
        snap: Snapshot,
        coverage: &[ReservationId],
        now: Instant,
    ) -> Result<(), Error> {
        // Replays never refresh freshness or change a newer installed generation.
        if self.last_generation.is_some_and(|g| snap.generation <= g) {
            return Err(Error::OutOfOrder);
        }
        if snap.captured_at > now {
            self.last_generation = Some(snap.generation);
            return Err(self.invalidate(Error::InvalidTelemetry));
        }
        if self.last_capture.is_some_and(|t| snap.captured_at <= t) {
            return Err(Error::OutOfOrder);
        }
        if self.fresh(now).is_err() {
            self.policy = Policy::default();
        }
        self.last_generation = Some(snap.generation);
        self.last_capture = Some(snap.captured_at);
        if now.duration_since(snap.captured_at) > self.ttl {
            return Err(self.invalidate(Error::Expired));
        }
        let physical = PHYSICAL_MIB * MIB;
        if snap.budget_bytes > physical
            || snap.local_used_bytes > physical
            || snap.global_used_bytes > physical
        {
            return Err(self.invalidate(Error::InvalidTelemetry));
        }
        let mut sample = Sample {
            budget_mib: bytes_to_mib_floor(snap.budget_bytes),
            usage_mib: bytes_to_mib_ceil(snap.local_used_bytes),
            global_mib: bytes_to_mib_ceil(snap.global_used_bytes),
            pending_mib: 0,
        };
        let base = sample
            .headroom()
            .map_err(|_| self.invalidate(Error::InvalidTelemetry))?;
        let mut credits = BTreeSet::new();
        let mut credited: u64 = 0;
        for id in coverage {
            let Some(entry) = self.entries.get(id) else {
                return Err(self.invalidate(Error::InvalidAttribution));
            };
            if entry.phase != Phase::Confirmed
                || entry.confirmed_at.is_none_or(|t| t >= snap.captured_at)
                || !credits.insert(*id)
            {
                return Err(self.invalidate(Error::InvalidAttribution));
            }
            credited = credited
                .checked_add(entry.bytes)
                .ok_or_else(|| self.invalidate(Error::Overflow))?;
        }
        if credited > snap.local_used_bytes.min(snap.global_used_bytes) {
            return Err(self.invalidate(Error::InvalidAttribution));
        }
        let charge = self.pending + (self.confirmed - credited);
        sample.pending_mib = bytes_to_mib_ceil(charge);
        let decision = self
            .policy
            .update(sample)
            .map_err(|_| self.invalidate(Error::InvalidTelemetry))?;
        let budget_margin_bytes = base.effective_mib * MIB;
        if charge > budget_margin_bytes {
            self.last_shortfall = Some(Shortfall {
                generation: snap.generation,
                captured_at: snap.captured_at,
                charged_bytes: charge,
                budget_margin_bytes,
            });
        }
        self.credits = credits;
        self.credited = credited;
        self.observation = Ok(Observation {
            sampled: snap,
            headroom: base,
            pressure: decision.pressure,
        });
        Ok(())
    }

    fn admit(&mut self, kind: Request, bytes: u64, now: Instant) -> Result<ReservationId, Error> {
        if bytes == 0 {
            return Err(Error::ZeroSize);
        }
        let obs = self.fresh(now)?;
        let available = self.remaining(obs);
        if bytes > available {
            return Err(Error::InsufficientMargin);
        }
        let decision = Decision {
            pressure: obs.pressure,
            headroom: Headroom {
                effective_mib: bytes_to_mib_floor(available),
                ..obs.headroom
            },
        };
        if kind == Request::Optional && !decision.allow_optional(bytes_to_mib_ceil(bytes)) {
            return Err(Error::OptionalDenied);
        }
        let serial = self.last_id.checked_add(1).ok_or(Error::Overflow)?;
        let pending = self.pending.checked_add(bytes).ok_or(Error::Overflow)?;
        let id = ReservationId {
            manager: self.manager,
            serial,
        };
        self.entries.insert(
            id,
            Entry {
                bytes,
                phase: Phase::Pending,
                confirmed_at: None,
            },
        );
        self.pending = pending;
        self.last_id = serial;
        Ok(id)
    }

    fn transition(&mut self, id: ReservationId, target: Phase) -> Result<(), Error> {
        let terminal = {
            let entry = self.entries.get_mut(&id).ok_or(Error::UnknownId)?;
            match (entry.phase, target) {
                (Phase::Pending, Phase::Confirmed) => {
                    self.confirmed = self
                        .confirmed
                        .checked_add(entry.bytes)
                        .ok_or(Error::Overflow)?;
                    self.pending -= entry.bytes;
                    entry.confirmed_at = Some(Instant::now());
                }
                (Phase::Pending, Phase::Cancelled) => self.pending -= entry.bytes,
                (Phase::Confirmed, Phase::Released) => {
                    self.confirmed -= entry.bytes;
                    if self.credits.remove(&id) {
                        self.credited -= entry.bytes;
                    }
                }
                _ => return Err(Error::InvalidState(entry.phase)),
            }
            entry.phase = target;
            matches!(target, Phase::Cancelled | Phase::Released)
        };
        if terminal {
            self.terminal_order.push_back(id);
            while self.terminal_order.len() > self.max_terminal_records {
                let oldest = self.terminal_order.pop_front().expect("length checked");
                self.entries.remove(&oldest);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Manager(Arc<Mutex<Ledger>>);

impl Manager {
    pub fn new() -> Result<Self, Error> {
        Self::with_ttl(DEFAULT_TTL)
    }
    pub fn with_ttl(ttl: Duration) -> Result<Self, Error> {
        Self::with_limits(ttl, DEFAULT_MAX_TERMINAL_RECORDS)
    }
    pub fn with_limits(ttl: Duration, max_terminal_records: usize) -> Result<Self, Error> {
        static LAST_MANAGER: Mutex<u64> = Mutex::new(0);
        let mut scope = LAST_MANAGER.lock().map_err(|_| Error::Poisoned)?;
        *scope = scope.checked_add(1).ok_or(Error::Overflow)?;
        Ok(Self(Arc::new(Mutex::new(Ledger {
            manager: *scope,
            last_id: 0,
            ttl,
            max_terminal_records,
            terminal_order: VecDeque::new(),
            last_generation: None,
            last_capture: None,
            observation: Err(Error::NoTelemetry),
            policy: Policy::default(),
            entries: BTreeMap::new(),
            pending: 0,
            confirmed: 0,
            credits: BTreeSet::new(),
            credited: 0,
            last_shortfall: None,
        }))))
    }
    fn lock(&self) -> Result<MutexGuard<'_, Ledger>, Error> {
        self.0.lock().map_err(|_| Error::Poisoned)
    }
    pub fn publish(
        &self,
        snapshot: Snapshot,
        attributed_to_both: &[ReservationId],
    ) -> Result<(), Error> {
        let mut ledger = self.lock()?;
        ledger.publish(snapshot, attributed_to_both, Instant::now())
    }
    /// Publish against the caller's monotonic clock.
    pub fn publish_at(
        &self,
        snapshot: Snapshot,
        attributed_to_both: &[ReservationId],
        now: Instant,
    ) -> Result<(), Error> {
        self.lock()?.publish(snapshot, attributed_to_both, now)
    }
    pub fn reserve(&self, kind: Request, bytes: u64) -> Result<Pending, Error> {
        let mut ledger = self.lock()?;
        let id = ledger.admit(kind, bytes, Instant::now())?;
        Ok(Pending {
            manager: self.clone(),
            id,
        })
    }
    /// Admit against the same monotonic clock used to publish the observation.
    pub fn reserve_at(&self, kind: Request, bytes: u64, now: Instant) -> Result<Pending, Error> {
        let mut ledger = self.lock()?;
        let id = ledger.admit(kind, bytes, now)?;
        Ok(Pending {
            manager: self.clone(),
            id,
        })
    }
    pub fn phase(&self, id: ReservationId) -> Result<Phase, Error> {
        self.lock()?
            .entries
            .get(&id)
            .map(|e| e.phase)
            .ok_or(Error::UnknownId)
    }
    pub fn cancel(&self, id: ReservationId) -> Result<(), Error> {
        self.lock()?.transition(id, Phase::Cancelled)
    }
    pub fn confirm(&self, id: ReservationId) -> Result<(), Error> {
        self.lock()?.transition(id, Phase::Confirmed)
    }
    /// Caller must establish that the resource is destroyed before releasing its charge.
    pub fn release(&self, id: ReservationId) -> Result<(), Error> {
        self.lock()?.transition(id, Phase::Released)
    }
    pub fn status(&self) -> Result<Status, Error> {
        let l = self.lock()?;
        let fresh = l.fresh(Instant::now());
        Ok(Status {
            last_generation: l.last_generation,
            pending_bytes: l.pending,
            confirmed_bytes: l.confirmed,
            credited_bytes: l.credited,
            remaining_bytes: fresh.map(|o| l.remaining(o)),
            pressure: fresh.map(|o| o.pressure),
            last_shortfall: l.last_shortfall,
        })
    }
}

#[must_use = "dropping the pending handle cancels a still-pending reservation"]
#[derive(Debug)]
pub struct Pending {
    manager: Manager,
    id: ReservationId,
}
impl Pending {
    pub fn id(&self) -> ReservationId {
        self.id
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        // Drop cannot return an error. A poisoned ledger remains closed to every public call.
        // A prior explicit transition won the race and must not be undone.
        let _ = self.manager.cancel(self.id);
    }
}

#[cfg(test)]
mod tests;
