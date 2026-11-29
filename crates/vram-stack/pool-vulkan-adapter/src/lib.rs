#![forbid(unsafe_code)]
//! CPU-only ownership model. One adapter represents one selected memory type.
//! Caller must register each submission before exposing it to the backend.
//! Commands are synchronous bookkeeping; wait for the backend outside any lock.
use memory_pool::{Fit, ParentId, Pool, Region};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

pub use memory_pool::ParentId as BlockId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Buffer,
    LinearImage,
    OptimalImage,
}
#[derive(Debug, Clone, Copy)]
pub struct Requirements {
    pub nominal: u64,
    pub physical: u64,
    pub alignment: u64,
    pub memory_type_bits: u32,
    pub memory_type: u32,
    pub heap: u32,
    pub class: Class,
    pub requires_dedicated: bool,
    pub prefers_dedicated: bool,
    pub resource: u64,
    pub owner: u64,
}
#[derive(Debug, Clone, Copy)]
pub enum Preference {
    UseDedicated,
    UsePool,
}
pub struct Config {
    pub fit: Fit,
    pub parent_size: u64,
    pub max_parents: usize,
    pub max_dedicated_bytes: u64,
    pub max_records: usize,
    pub queues: u32,
    pub memory_type: u32,
    pub heap: u32,
    pub granularity: u64,
    pub preference: Preference,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id {
    generation: u64,
    serial: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Queue {
    generation: u64,
    index: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Life {
    Active,
    Retired,
    Reclaimable,
    Released,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Overflow,
    Incompatible,
    UnsupportedClass,
    Limit,
    DuplicateResource,
    WrongGeneration,
    Unknown,
    WrongOwner,
    WrongState,
    DuplicateValue,
    OutOfOrder,
    BeyondSubmitted,
    Uncertain,
    Pool(memory_pool::Error),
}
impl From<memory_pool::Error> for Error {
    fn from(value: memory_pool::Error) -> Self {
        Self::Pool(value)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Pool(Region),
    Dedicated { bytes: u64 },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allocation {
    pub id: Id,
    pub placement: Placement,
}
struct Entry {
    req: Requirements,
    placement: Placement,
    life: Life,
    uncertain: bool,
    uses: BTreeMap<u32, u64>,
}
#[derive(Default)]
struct Timeline {
    submitted: u64,
    complete: u64,
    lost: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub active: usize,
    pub retired: usize,
    pub reclaimable: usize,
    pub terminal: usize,
    pub uncertain: usize,
    pub free_intervals: usize,
    pub parents: usize,
    pub tracked_dependencies: usize,
    /// Peak sum of logical entries, including the mirrored placement and identity indexes.
    pub peak_entries: usize,
    pub dedicated_bytes: u64,
    pub pooled_bytes: u64,
}

pub struct Adapter {
    c: Config,
    pool: Pool,
    generation: u64,
    serial: u64,
    records: BTreeMap<Id, Entry>,
    resources: BTreeSet<(u64, u64)>,
    timelines: Vec<Timeline>,
    positions: BTreeMap<ParentId, BTreeMap<u64, u64>>,
    free_intervals: usize,
    pooled_regions: usize,
    dependencies: usize,
    dedicated: u64,
    peak: usize,
}
impl Adapter {
    pub fn new(c: Config) -> Result<Self, Error> {
        if c.memory_type >= 32
            || c.heap >= 16
            || c.max_records == 0
            || !(1..=32).contains(&c.queues)
            || !c.granularity.is_power_of_two()
        {
            return Err(Error::Invalid);
        }
        // Bound the sum used by metadata accounting and the two commitment classes.
        c.max_records
            .checked_mul(44)
            .and_then(|n| n.checked_add(140))
            .ok_or(Error::Overflow)?;
        c.parent_size
            .checked_mul(u64::try_from(c.max_parents).map_err(|_| Error::Overflow)?)
            .and_then(|n| n.checked_add(c.max_dedicated_bytes))
            .ok_or(Error::Overflow)?;
        if c.max_parents > c.max_records {
            return Err(Error::Invalid);
        }
        let pool = Pool::new(c.fit, c.parent_size, c.max_parents, 1)?;
        static GENERATION: AtomicU64 = AtomicU64::new(0);
        let generation = GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .map_err(|_| Error::Overflow)?
            + 1;
        let timelines = (0..c.queues).map(|_| Timeline::default()).collect();
        let mut a = Self {
            c,
            pool,
            generation,
            serial: 0,
            records: BTreeMap::new(),
            resources: BTreeSet::new(),
            timelines,
            positions: BTreeMap::new(),
            free_intervals: 0,
            pooled_regions: 0,
            dependencies: 0,
            dedicated: 0,
            peak: 0,
        };
        a.record_peak();
        Ok(a)
    }
    fn record_peak(&mut self) {
        let count = self.records.len()
            + self.resources.len()
            + self.timelines.len()
            + self.dependencies
            + 2 * (self.free_intervals + self.pooled_regions + self.positions.len());
        self.peak = self.peak.max(count);
    }
    fn index(&self, q: Queue) -> Result<usize, Error> {
        if q.generation != self.generation {
            return Err(Error::WrongGeneration);
        }
        if q.index >= self.c.queues {
            return Err(Error::Unknown);
        }
        Ok(q.index as usize)
    }
    pub fn queue(&self, index: u32) -> Result<Queue, Error> {
        let q = Queue {
            generation: self.generation,
            index,
        };
        self.index(q)?;
        Ok(q)
    }
    fn entry(&self, id: Id) -> Result<&Entry, Error> {
        if id.generation != self.generation {
            return Err(Error::WrongGeneration);
        }
        self.records.get(&id).ok_or(Error::Unknown)
    }
    pub fn state(&self, id: Id) -> Result<Life, Error> {
        Ok(self.entry(id)?.life)
    }
    fn owner(&self, id: Id, owner: u64) -> Result<&Entry, Error> {
        let e = self.entry(id)?;
        if e.req.owner != owner {
            return Err(Error::WrongOwner);
        }
        Ok(e)
    }
    pub fn allocate(&mut self, r: Requirements) -> Result<Allocation, Error> {
        if r.nominal == 0
            || r.physical < r.nominal
            || !r.alignment.is_power_of_two()
            || r.memory_type >= 32
            || r.heap >= 16
            || r.memory_type_bits == 0
            || r.owner == 0
            || r.resource == 0
        {
            return Err(Error::Invalid);
        }
        if r.memory_type != self.c.memory_type
            || r.heap != self.c.heap
            || r.memory_type_bits & (1u32 << r.memory_type) == 0
        {
            return Err(Error::Incompatible);
        }
        if r.class != Class::Buffer {
            return Err(Error::UnsupportedClass);
        }
        if self.records.len() == self.c.max_records {
            return Err(Error::Limit);
        }
        if self.resources.contains(&(r.owner, r.resource)) {
            return Err(Error::DuplicateResource);
        }
        let serial = self.serial.checked_add(1).ok_or(Error::Overflow)?;
        let placement = if r.requires_dedicated
            || (r.prefers_dedicated && matches!(self.c.preference, Preference::UseDedicated))
        {
            let used = self
                .dedicated
                .checked_add(r.physical)
                .ok_or(Error::Overflow)?;
            if used > self.c.max_dedicated_bytes {
                return Err(Error::Limit);
            }
            self.dedicated = used;
            Placement::Dedicated { bytes: r.physical }
        } else {
            let span = self.pool.allocate(r.physical, r.alignment)?;
            self.change_span(span, true);
            Placement::Pool(span)
        };
        let id = Id {
            generation: self.generation,
            serial,
        };
        self.serial = serial;
        self.resources.insert((r.owner, r.resource));
        self.records.insert(
            id,
            Entry {
                req: r,
                placement,
                life: Life::Active,
                uncertain: false,
                uses: BTreeMap::new(),
            },
        );
        self.record_peak();
        Ok(Allocation { id, placement })
    }
    fn change_span(&mut self, r: Region, insert: bool) {
        let spans = self.positions.entry(r.parent).or_insert_with(|| {
            self.free_intervals += 1;
            BTreeMap::new()
        });
        let left = spans
            .range(..r.offset)
            .next_back()
            .map_or(0, |(_, end)| *end);
        let right = spans
            .range((
                std::ops::Bound::Excluded(r.offset),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .map_or(self.c.parent_size, |(start, _)| *start);
        let end = r.offset + r.occupied;
        let outer = usize::from(left < right);
        let inner = usize::from(left < r.offset) + usize::from(end < right);
        if insert {
            assert!(spans.insert(r.offset, end).is_none());
            self.free_intervals = self.free_intervals + inner - outer;
            self.pooled_regions += 1;
        } else {
            assert_eq!(spans.remove(&r.offset), Some(end));
            self.free_intervals = self.free_intervals + outer - inner;
            self.pooled_regions -= 1;
        }
    }

    /// Register one batch, containing every allocation used at this queue value.
    /// A failed worker must not translate to cancellation or region release.
    pub fn submit(&mut self, q: Queue, value: u64, resources: &[(Id, u64)]) -> Result<(), Error> {
        let i = self.index(q)?;
        if value == 0 || resources.is_empty() {
            return Err(Error::Invalid);
        }
        if self.timelines[i].lost {
            return Err(Error::Uncertain);
        }
        let old = self.timelines[i].submitted;
        if value == old {
            return Err(Error::DuplicateValue);
        }
        if value < old {
            return Err(Error::OutOfOrder);
        }
        for &(id, owner) in resources {
            let e = self.owner(id, owner)?;
            if e.uncertain {
                return Err(Error::Uncertain);
            }
            if e.life != Life::Active {
                return Err(Error::WrongState);
            }
        }
        self.timelines[i].submitted = value;
        for &(id, _) in resources {
            let e = self.records.get_mut(&id).expect("validated entry");
            self.dependencies += usize::from(e.uses.insert(q.index, value).is_none());
        }
        self.record_peak();
        Ok(())
    }

    /// Quarantine after uncertain dispatch, teardown or loss of completion authority.
    /// A quarantined region remains charged for the lifetime of this adapter.
    pub fn mark_uncertain(&mut self, id: Id, owner: u64) -> Result<(), Error> {
        if self.owner(id, owner)?.life == Life::Released {
            return Err(Error::WrongState);
        }
        let e = self.records.get_mut(&id).expect("validated entry");
        e.uncertain = true;
        if e.life == Life::Reclaimable {
            e.life = Life::Retired;
        }
        Ok(())
    }

    /// Freeze the usage list. Backend callers must synchronize worker lifecycle with this call.
    pub fn retire(&mut self, id: Id, owner: u64) -> Result<(), Error> {
        if self.owner(id, owner)?.life != Life::Active {
            return Err(Error::WrongState);
        }
        let e = self.records.get_mut(&id).expect("validated entry");
        e.life = Life::Retired;
        Self::ready(e, &self.timelines);
        Ok(())
    }
    fn ready(e: &mut Entry, timelines: &[Timeline]) {
        if e.life == Life::Retired
            && !e.uncertain
            && e.uses
                .iter()
                .all(|(&q, &v)| timelines[q as usize].complete >= v)
        {
            e.life = Life::Reclaimable;
        }
    }
    /// Completion observations are cumulative, within a single queue and adapter generation.
    pub fn complete(&mut self, q: Queue, value: u64) -> Result<(), Error> {
        let i = self.index(q)?;
        let t = &mut self.timelines[i];
        if t.lost {
            return Err(Error::Uncertain);
        }
        if value == t.complete {
            return Err(Error::DuplicateValue);
        }
        if value < t.complete {
            return Err(Error::OutOfOrder);
        }
        if value > t.submitted {
            return Err(Error::BeyondSubmitted);
        }
        t.complete = value;
        for e in self.records.values_mut() {
            Self::ready(e, &self.timelines);
        }
        Ok(())
    }
    /// Invalidate this queue as a completion authority. Outstanding regions stay charged.
    pub fn lose_queue(&mut self, q: Queue) -> Result<(), Error> {
        let i = self.index(q)?;
        self.timelines[i].lost = true;
        let complete = self.timelines[i].complete;
        for e in self.records.values_mut() {
            if e.uses.get(&q.index).is_some_and(|&v| v > complete) {
                e.uncertain = true;
                if e.life == Life::Reclaimable {
                    e.life = Life::Retired;
                }
            }
        }
        Ok(())
    }
    /// Physical integration must destroy the bound object before reclaiming its interval.
    pub fn reclaim(&mut self, id: Id, owner: u64) -> Result<(), Error> {
        let e = self.owner(id, owner)?;
        if e.uncertain {
            return Err(Error::Uncertain);
        }
        if e.life != Life::Reclaimable {
            return Err(Error::WrongState);
        }
        match e.placement {
            Placement::Pool(span) => {
                self.pool.free(span.id)?;
                self.change_span(span, false);
            }
            Placement::Dedicated { bytes } => self.dedicated -= bytes,
        }
        let e = self.records.get_mut(&id).expect("validated entry");
        self.dependencies -= e.uses.len();
        e.uses.clear();
        e.life = Life::Released;
        self.record_peak();
        Ok(())
    }
    /// Only terminal records may be purged. Allocation IDs are never recycled.
    pub fn forget(&mut self, id: Id, owner: u64) -> Result<(), Error> {
        let e = self.owner(id, owner)?;
        if e.life != Life::Released {
            return Err(Error::WrongState);
        }
        self.resources.remove(&(owner, e.req.resource));
        self.records.remove(&id);
        Ok(())
    }
    pub fn remove_parent(&mut self, id: BlockId) -> Result<(), Error> {
        self.pool.remove_parent(id)?;
        assert!(self.positions.remove(&id).is_some_and(|p| p.is_empty()));
        self.free_intervals -= 1;
        Ok(())
    }
    pub fn metadata(&self) -> Metadata {
        let mut m = Metadata {
            free_intervals: self.free_intervals,
            parents: self.positions.len(),
            peak_entries: self.peak,
            tracked_dependencies: self.dependencies,
            dedicated_bytes: self.dedicated,
            pooled_bytes: self.c.parent_size * self.positions.len() as u64,
            ..Metadata::default()
        };
        for e in self.records.values() {
            match e.life {
                Life::Active => m.active += 1,
                Life::Retired => m.retired += 1,
                Life::Reclaimable => m.reclaimable += 1,
                Life::Released => m.terminal += 1,
            }
            m.uncertain += usize::from(e.uncertain);
        }
        m
    }
    pub fn verify(&self) -> Result<(), &'static str> {
        self.pool.verify()?;
        let mut index: BTreeMap<_, BTreeMap<_, _>> = self
            .pool
            .parents()
            .map(|id| (id, BTreeMap::new()))
            .collect();
        let mut dedicated = 0;
        let mut deps = 0;
        let mut pooled = 0;
        let mut slots = BTreeSet::new();
        for e in self.records.values() {
            if !slots.insert((e.req.owner, e.req.resource)) {
                return Err("duplicate resource");
            }
            if e.life == Life::Released {
                if !e.uses.is_empty() || e.uncertain {
                    return Err("terminal uses");
                }
                continue;
            }
            deps += e.uses.len();
            let ready = !e.uncertain
                && e.uses
                    .iter()
                    .all(|(&q, &v)| self.timelines[q as usize].complete >= v);
            if (e.life == Life::Reclaimable && !ready) || (e.life == Life::Retired && ready) {
                return Err("readiness");
            }
            match e.placement {
                Placement::Dedicated { bytes } => dedicated += bytes,
                Placement::Pool(r) => {
                    if !r.offset.is_multiple_of(e.req.alignment) || r.occupied < e.req.physical {
                        return Err("physical requirements");
                    }
                    if index
                        .get_mut(&r.parent)
                        .ok_or("parent missing")?
                        .insert(r.offset, r.offset + r.occupied)
                        .is_some()
                    {
                        return Err("overlap");
                    }
                    pooled += 1;
                }
            }
        }
        let mut free = 0;
        for spans in index.values() {
            let mut end = 0;
            for (&start, &next) in spans {
                if start < end || next > self.c.parent_size {
                    return Err("partition overlap");
                }
                free += usize::from(start > end);
                end = next;
            }
            free += usize::from(end < self.c.parent_size);
        }
        if index != self.positions
            || free != self.free_intervals
            || slots != self.resources
            || (dedicated, deps, pooled) != (self.dedicated, self.dependencies, self.pooled_regions)
            || self.pool.stats().active != pooled
        {
            return Err("metadata disagreement");
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests;
