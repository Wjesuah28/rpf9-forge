#![forbid(unsafe_code)]
use memory_pool::{Fit, Pool, Region};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use vram_policy::{Policy, Pressure, Sample};

mod evidence;
pub use evidence::Evidence;

pub const MIB: u64 = 1 << 20;
const TTL_MS: u64 = 500;
const TICK: u64 = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Persistent,
    Dynamic,
    Transient,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub size: u64,
    pub kind: u8,
    pub heap: u8,
    pub class: Class,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Active,
    Draining,
    Retained,
    Evicting,
    Released,
    Quarantined,
    Pending,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Immediate,
    Fixed,
    Ttl,
    Lru,
    Weighted,
    Adaptive,
    WorkingSet,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Clock,
    Stale,
    Invalid,
    Order,
    Capacity,
    Unsafe,
    Unknown,
    Frozen,
    Overflow,
    Pool(memory_pool::Error),
}
impl From<memory_pool::Error> for Error {
    fn from(e: memory_pool::Error) -> Self {
        Self::Pool(e)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub strategy: Strategy,
    pub fit: Fit,
    pub segregate: bool,
    pub warm_floor: bool,
    pub backoff: [u64; 3],
    pub max_parents: usize,
    pub max_records: usize,
    pub max_resources: usize,
}
type Id = u64;
struct Parent {
    key: Key,
    state: State,
    dedicated: bool,
    pool: Option<Pool>,
    members: BTreeSet<Id>,
    empty_at: u64,
    protect_until: u64,
    eviction: Option<Eviction>,
}
struct Resource {
    parent: Id,
    slot: Option<Region>,
    payload: u64,
    occupied: u64,
    fence: Option<u64>,
}
#[derive(Default)]
struct History {
    score: u64,
    touched: u64,
    last_release: Option<u64>,
    releases: VecDeque<u64>,
    last_replacement: Option<u64>,
    recurrent: Option<u64>,
    peak: usize,
    peak_at: u64,
}
impl History {
    fn working_set(&self, now: u64) -> usize {
        self.peak >> ((now - self.peak_at) / 12_000).min(usize::BITS as u64 - 1)
    }
    fn demand(&mut self, now: u64, active: usize) {
        if active >= self.working_set(now) {
            self.peak = active;
            self.peak_at = now;
        }
    }
    fn prune_releases(&mut self, now: u64) {
        while self.releases.front().is_some_and(|t| now - *t > 5000) {
            self.releases.pop_front();
        }
    }
    fn heat(&self, now: u64) -> u64 {
        self.score >> ((now - self.touched) / 5_000).min(63)
    }
    fn touch(&mut self, now: u64) {
        self.score = (self.heat(now) * 3 / 4 + 256).min(1024);
        self.touched = now;
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub committed: u64,
    pub payload: u64,
    pub occupied: u64,
    pub padding: u64,
    pub retired: u64,
    pub free: u64,
    pub retained: u64,
    pub evicting: u64,
    pub quarantined: u64,
    pub pending: u64,
    pub unreconciled: u64,
    pub dedicated: u64,
    pub external: u64,
    pub largest: u64,
    pub active_records: usize,
    pub terminal_records: usize,
    pub retained_parents: usize,
    pub evicting_parents: usize,
    pub quarantined_parents: usize,
    pub resources: usize,
}
#[derive(Debug, Default)]
pub struct Counts {
    pub alloc: u64,
    pub free: u64,
    pub hit: u64,
    pub requests: u64,
    pub thrash: u64,
    pub transitions: u64,
    pub purged: u64,
    pub replacements: u64,
    pub episodes: u64,
    pub close_evictions: u64,
    pub records_peak: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestResult {
    Placed,
    Allocate(Id),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Confirmed,
    Rejected,
    Ambiguous,
}

#[derive(Debug)]
pub struct Eviction {
    pub id: u64,
    pub key: Key,
    pub primary: &'static str,
    pub applicable: String,
    pub base: usize,
    pub dynamic: usize,
    pub working: usize,
    pub heat: u64,
    pub backoff: u64,
    pub age: u64,
    pub min: u64,
    pub ttl: u64,
    pub pressure: Pressure,
    pub margin: u64,
    pub quota: u64,
    pub target: u64,
    pub retained: u64,
    pub evicting: u64,
    pub debt: u64,
    pub protected: bool,
    pub competing_classes: usize,
    pub weight: u64,
}
pub struct Engine {
    cfg: Config,
    now: u64,
    last_tick: Option<u64>,
    snapshot: Option<(u64, u64, Sample)>,
    last_gen: Option<u64>,
    last_capture: Option<u64>,
    policy: Policy,
    pressure: Pressure,
    parents: BTreeMap<Id, Parent>,
    resources: BTreeMap<Id, Resource>,
    history: BTreeMap<Key, History>,
    debt: BTreeMap<(u64, Id), u64>,
    diagnostics: VecDeque<Id>,
    next_parent: Id,
    last_req: Id,
    frozen: bool,
    closing: bool,
    pruning: bool,
    essential_waiting: u64,
    completed: u64,
    evidence: evidence::Gate,
    counts: Counts,
}

impl Engine {
    pub fn new(cfg: Config) -> Result<Self, Error> {
        if cfg.max_parents == 0
            || cfg.max_resources == 0
            || cfg.max_records < cfg.max_parents
            || cfg.backoff[0] != 1
            || cfg.backoff.windows(2).any(|x| x[0] > x[1])
            || cfg.backoff[2] > 4
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            cfg,
            now: 0,
            last_tick: None,
            snapshot: None,
            last_gen: None,
            last_capture: None,
            policy: Policy::default(),
            pressure: Pressure::Critical,
            parents: BTreeMap::new(),
            resources: BTreeMap::new(),
            history: BTreeMap::new(),
            debt: BTreeMap::new(),
            diagnostics: VecDeque::new(),
            next_parent: 0,
            last_req: 0,
            frozen: false,
            closing: false,
            pruning: false,
            essential_waiting: 0,
            completed: 0,
            evidence: evidence::Gate::default(),
            counts: Counts::default(),
        })
    }
    pub fn time(&mut self, ms: u64) -> Result<(), Error> {
        if ms < self.now {
            return Err(Error::Clock);
        }
        self.now = ms;
        Ok(())
    }
    fn fresh(&self) -> Option<Sample> {
        self.snapshot
            .filter(|(_, ts, _)| self.now - *ts <= TTL_MS)
            .map(|(_, _, s)| s)
    }
    fn ledger_charge(&self) -> u64 {
        self.parents
            .values()
            .filter(|p| p.state != State::Released)
            .map(|p| p.key.size)
            .chain(self.debt.values().copied())
            .fold(0, u64::saturating_add)
    }
    fn adjusted(&self, mut s: Sample) -> Sample {
        s.pending_mib = s
            .pending_mib
            .saturating_add(self.ledger_charge().div_ceil(MIB));
        s
    }
    pub fn snapshot(&mut self, g: u64, captured: u64, s: Sample) -> Result<(), Error> {
        if self.last_gen.is_some_and(|v| g <= v) || self.last_capture.is_some_and(|v| captured <= v)
        {
            return Err(Error::Order);
        }
        self.last_gen = Some(g);
        if captured > self.now || self.now - captured > TTL_MS || s.headroom().is_err() {
            self.snapshot = None;
            self.policy = Policy::default();
            self.set_pressure(Pressure::Critical);
            return Err(Error::Stale);
        }
        if self.fresh().is_none() {
            self.policy = Policy::default();
        }
        self.last_capture = Some(captured);
        self.debt.retain(|&(t, _), _| t >= captured);
        self.purge();
        self.snapshot = Some((g, captured, s));
        let decision = self
            .policy
            .update(self.adjusted(s))
            .map_err(|_| Error::Invalid)?;
        self.set_pressure(decision.pressure);
        if self.margin().is_some_and(|m| m >= self.essential_waiting) {
            self.essential_waiting = 0;
        }
        Ok(())
    }
    fn purge(&mut self) {
        let indebted: BTreeSet<_> = self.debt.keys().map(|&(_, id)| id).collect();
        self.parents.retain(|&id, p| {
            if p.state != State::Released || !p.members.is_empty() || indebted.contains(&id) {
                return true;
            }
            self.counts.purged = self.counts.purged.saturating_add(1);
            if self.diagnostics.len() == 64 {
                self.diagnostics.pop_front();
            }
            self.diagnostics.push_back(id);
            false
        });
    }
    pub fn diagnostics_len(&self) -> usize {
        self.diagnostics.len()
    }
    pub fn records_len(&self) -> usize {
        self.parents.len()
    }
    pub fn admission_frozen(&self) -> bool {
        self.frozen
    }
    fn observe_demand(&mut self, key: Key) {
        let n = self
            .parents
            .values()
            .filter(|p| {
                !p.dedicated && p.key == key && matches!(p.state, State::Active | State::Pending)
            })
            .count();
        self.history.entry(key).or_default().demand(self.now, n);
    }
    fn set_pressure(&mut self, p: Pressure) {
        self.counts.transitions += u64::from(self.pressure != p);
        self.pressure = p;
    }
    pub fn pressure(&self) -> Pressure {
        if self.fresh().is_none() {
            Pressure::Critical
        } else {
            self.pressure
        }
    }
    pub fn margin(&self) -> Option<u64> {
        self.fresh()
            .and_then(|s| self.adjusted(s).headroom().ok())
            .map(|h| h.effective_mib * MIB)
    }
    pub fn quota(&self) -> u64 {
        let margin = self.margin().unwrap_or(0);
        match self.pressure() {
            Pressure::Normal => (192 * MIB).min(margin * 12 / 100),
            Pressure::Elevated => (48 * MIB).min(margin * 8 / 100),
            Pressure::Critical => 0,
        }
    }
    fn base_limit(&self, key: Key) -> usize {
        match (self.pressure(), key.size / MIB) {
            (Pressure::Normal, 4) => 4,
            (Pressure::Normal, 16) => 2,
            (Pressure::Normal, 64) => 1,
            (Pressure::Elevated, 4) => 2,
            (Pressure::Elevated, 16) => 1,
            _ => 0,
        }
    }
    fn class_limit(&self, key: Key) -> usize {
        let base = self.base_limit(key);
        if self.cfg.strategy != Strategy::WorkingSet || self.pressure() != Pressure::Normal {
            return base;
        }
        let Some(h) = self.history.get(&key) else {
            return base;
        };
        if h.recurrent.is_none_or(|t| self.now - t > 12_000) || h.heat(self.now) < 384 {
            return base;
        }
        let ceiling = match key.size / MIB {
            4 => 8,
            16 => 12,
            64 => 2,
            _ => base,
        };
        h.working_set(self.now).clamp(base, ceiling)
    }
    fn key(&self, mut k: Key) -> Key {
        if !self.cfg.segregate {
            k.class = Class::Dynamic;
        }
        k
    }
    pub fn request(
        &mut self,
        r: Id,
        key: Key,
        bytes: u64,
        align: u64,
        dedicated: bool,
    ) -> Result<RequestResult, Error> {
        if self.frozen || self.closing {
            return Err(Error::Frozen);
        }
        if r <= self.last_req
            || self.resources.len() >= self.cfg.max_resources
            || ![4 * MIB, 16 * MIB, 64 * MIB].contains(&key.size)
            || bytes == 0
            || !align.is_power_of_two()
            || key.kind >= 32
            || key.heap >= 16
            || (!dedicated && bytes > key.size)
        {
            return Err(Error::Invalid);
        }
        let margin = self.margin().ok_or(Error::Stale)?;
        let key = self.key(key);
        self.last_req = r;
        self.counts.requests += 1;
        if !dedicated {
            for (&id, p) in &mut self.parents {
                if p.key != key
                    || p.dedicated
                    || !matches!(p.state, State::Active | State::Retained)
                {
                    continue;
                }
                let region = match p.pool.as_mut().expect("pooled").allocate(bytes, align) {
                    Ok(v) => v,
                    Err(memory_pool::Error::Capacity) => continue,
                    Err(e) => return Err(e.into()),
                };
                if p.state == State::Retained {
                    self.counts.hit += 1;
                    p.protect_until = self
                        .now
                        .saturating_add((2 * (self.now - p.empty_at).min(2500)).clamp(750, 5000));
                    self.history.entry(key).or_default().recurrent = Some(self.now);
                }
                p.state = State::Active;
                p.members.insert(r);
                self.resources.insert(
                    r,
                    Resource {
                        parent: id,
                        slot: Some(region),
                        payload: bytes,
                        occupied: region.occupied,
                        fence: None,
                    },
                );
                self.history.entry(key).or_default().touch(self.now);
                self.observe_demand(key);
                return Ok(RequestResult::Placed);
            }
        }
        let physical = if dedicated { bytes } else { key.size };
        if physical > margin && self.cfg.strategy == Strategy::WorkingSet {
            self.essential_waiting = self.essential_waiting.max(physical);
        }
        if self.parents.len() >= self.cfg.max_records
            || physical > margin
            || self
                .parents
                .values()
                .filter(|p| p.state != State::Released)
                .count()
                >= self.cfg.max_parents
        {
            return Err(Error::Capacity);
        }
        let id = self.next_parent.checked_add(1).ok_or(Error::Overflow)?;
        let key = Key {
            size: physical,
            ..key
        };
        let (pool, slot, occupied) = if dedicated {
            (None, None, bytes)
        } else {
            let mut pool = Pool::new(self.cfg.fit, physical, 1, 256)?;
            let r = pool.allocate(bytes, align)?;
            (Some(pool), Some(r), r.occupied)
        };
        self.next_parent = id;
        self.parents.insert(
            id,
            Parent {
                key,
                state: State::Pending,
                dedicated,
                pool,
                members: BTreeSet::from([r]),
                empty_at: 0,
                protect_until: 0,
                eviction: None,
            },
        );
        self.resources.insert(
            r,
            Resource {
                parent: id,
                slot,
                payload: bytes,
                occupied,
                fence: None,
            },
        );
        self.counts.records_peak = self.counts.records_peak.max(self.parents.len());
        if !dedicated {
            self.observe_demand(key);
        }
        Ok(RequestResult::Allocate(id))
    }
    pub fn allocation(&mut self, id: Id, result: Outcome) -> Result<(), Error> {
        let p = self.parents.get_mut(&id).ok_or(Error::Unknown)?;
        if p.state != State::Pending {
            return Err(Error::Unsafe);
        }
        if result == Outcome::Rejected {
            let r = *p.members.first().expect("pending owner");
            self.resources.remove(&r);
            p.members.clear();
            p.pool = None;
            p.state = State::Released;
            self.purge();
            return Ok(());
        }
        if result == Outcome::Ambiguous {
            p.state = State::Quarantined;
            self.frozen = true;
            return Ok(());
        }
        self.counts.alloc += 1;
        p.state = State::Active;
        if !p.dedicated {
            let h = self.history.entry(p.key).or_default();
            if h.last_release.is_some_and(|t| self.now - t <= 5000) {
                self.counts.thrash += 1;
                h.last_release = None;
            }
            h.prune_releases(self.now);
            if h.releases.pop_front().is_some() {
                self.counts.replacements += 1;
                if h.last_replacement.is_none_or(|t| self.now - t > 5000) {
                    self.counts.episodes += 1;
                }
                h.last_replacement = Some(self.now);
                h.recurrent = Some(self.now);
            }
            h.touch(self.now);
        }
        Ok(())
    }
    pub fn bind_owner(&mut self, owner: u64, generation: u64) -> Result<(), Error> {
        self.evidence.bind(owner, generation)
    }
    /// Record all dependencies before the simulated owner can acknowledge dispatch.
    pub fn prepare_batch(&mut self, k: Evidence, ids: &[Id]) -> Result<(), Error> {
        if self.frozen || ids.is_empty() || k.batch <= self.completed {
            return Err(Error::Unsafe);
        }
        let mut unique = BTreeSet::new();
        for id in ids {
            let r = self.resources.get(id).ok_or(Error::Unknown)?;
            let p = &self.parents[&r.parent];
            if r.fence.is_some()
                || !matches!(p.state, State::Active | State::Draining)
                || !unique.insert(*id)
            {
                return Err(Error::Unsafe);
            }
        }
        self.evidence.prepare(k)?;
        for &id in ids {
            self.retire(id, k.batch)?;
        }
        Ok(())
    }
    pub fn sent(&mut self, k: Evidence) -> Result<(), Error> {
        if self.frozen {
            return Err(Error::Frozen);
        }
        self.evidence.sent(k)
    }
    pub fn observe_completion(&mut self, k: Evidence) -> Result<(), Error> {
        if self.frozen {
            return Err(Error::Frozen);
        }
        self.evidence.done(k)?;
        self.complete(k.batch)
    }
    fn retire(&mut self, r: Id, fence: u64) -> Result<(), Error> {
        let e = self.resources.get_mut(&r).ok_or(Error::Unknown)?;
        let p = self.parents.get_mut(&e.parent).ok_or(Error::Unknown)?;
        if e.fence.is_some()
            || !matches!(p.state, State::Active | State::Draining)
            || fence <= self.completed
        {
            return Err(Error::Unsafe);
        }
        e.fence = Some(fence);
        if p.members
            .iter()
            .all(|id| self.resources[id].fence.is_some())
        {
            p.state = State::Draining;
        }
        Ok(())
    }
    /// Simulated backend reports an in-order completed prefix; no Vulkan authority here.
    fn complete(&mut self, value: u64) -> Result<(), Error> {
        if value <= self.completed {
            return Err(Error::Order);
        }
        self.completed = value;
        Ok(())
    }
    pub fn destroyed(&mut self, r: Id) -> Result<(), Error> {
        let e = self.resources.get(&r).ok_or(Error::Unknown)?;
        let p = &self.parents[&e.parent];
        if !matches!(p.state, State::Active | State::Draining)
            || e.fence.is_none_or(|f| f > self.completed)
        {
            return Err(Error::Unsafe);
        }
        self.remove_resource(r)
    }
    /// Roll back a placement that has never been prepared for dispatch.
    pub fn discard_unsubmitted(&mut self, r: Id) -> Result<(), Error> {
        let e = self.resources.get(&r).ok_or(Error::Unknown)?;
        if e.fence.is_some() || self.parents[&e.parent].state != State::Active {
            return Err(Error::Unsafe);
        }
        self.remove_resource(r)
    }
    fn remove_resource(&mut self, r: Id) -> Result<(), Error> {
        let e = &self.resources[&r];
        let p = self.parents.get_mut(&e.parent).ok_or(Error::Unknown)?;
        if let Some(slot) = e.slot {
            p.pool.as_mut().expect("pooled").free(slot.id)?;
        }
        p.members.remove(&r);
        self.resources.remove(&r);
        if p.members.is_empty() {
            p.empty_at = self.now;
            p.state = State::Retained;
        }
        Ok(())
    }
    pub fn quarantine(&mut self, id: Id) -> Result<(), Error> {
        let p = self.parents.get_mut(&id).ok_or(Error::Unknown)?;
        if p.state == State::Released {
            return Err(Error::Unsafe);
        }
        p.state = State::Quarantined;
        self.frozen = true;
        Ok(())
    }
    pub fn close(&mut self) {
        self.closing = true;
    }
    pub fn state(&self, id: Id) -> Option<State> {
        self.parents.get(&id).map(|p| p.state)
    }
    pub fn parent_of(&self, r: Id) -> Option<Id> {
        self.resources.get(&r).map(|e| e.parent)
    }
    /// Offset and extent within the parent returned by `parent_of`.
    pub fn region(&self, r: Id) -> Option<Region> {
        self.resources.get(&r)?.slot
    }
    fn timers(&self, key: Key) -> (u64, u64) {
        let (base, min): (u64, u64) = match (self.pressure(), key.size / MIB) {
            (Pressure::Normal, 4) => (12_000, 2_000),
            (Pressure::Normal, 16) => (8_000, 2_000),
            (Pressure::Normal, 64) => (4_000, 2_000),
            (Pressure::Elevated, 4) => (3_000, 750),
            (Pressure::Elevated, 16) => (2_000, 750),
            _ => (0, 0),
        };
        let heat = self.history.get(&key).map_or(0, |h| h.heat(self.now));
        let factor = if matches!(self.cfg.strategy, Strategy::Adaptive | Strategy::WorkingSet) {
            self.cfg.backoff[usize::from(heat >= 384) + usize::from(heat >= 640)]
        } else {
            1
        };
        ((base * factor).min(30_000), min)
    }
    fn count_classes(&self) -> BTreeMap<Key, usize> {
        let mut counts = BTreeMap::new();
        for p in self
            .parents
            .values()
            .filter(|p| p.state == State::Retained && !p.dedicated)
        {
            *counts.entry(p.key).or_default() += 1;
        }
        counts
    }
    fn victim_weight(&self, p: &Parent) -> u64 {
        let age = self.now - p.empty_at;
        let heat = self.history.get(&p.key).map_or(0, |h| h.heat(self.now));
        let size = p.key.size / MIB;
        match self.cfg.strategy {
            Strategy::Ttl => age.saturating_sub(self.timers(p.key).0),
            Strategy::Lru | Strategy::Immediate | Strategy::Fixed => age,
            Strategy::Weighted | Strategy::Adaptive | Strategy::WorkingSet => {
                age.saturating_mul(size).saturating_mul(1024) / (256 + heat)
            }
        }
    }
    /// Targets exclude already scheduled releases. Physical charges never do.
    pub fn maintenance(&mut self) -> Vec<Id> {
        let pressure = self.pressure();
        let periodic = !self.last_tick.is_some_and(|t| self.now - t < TICK);
        if periodic {
            self.last_tick = Some(self.now);
        }
        let cap = match pressure {
            Pressure::Normal => 1,
            Pressure::Elevated => 2,
            Pressure::Critical => usize::MAX,
        };
        let mut general = 0;
        let mut victims = Vec::new();
        loop {
            let stats = self.stats();
            let retained = stats.retained;
            let urgent = self
                .margin()
                .is_some_and(|m| self.essential_waiting > m.saturating_add(stats.evicting));
            let quota = self.quota();
            if retained > quota {
                self.pruning = true;
            }
            let target = if self.pruning { quota * 7 / 10 } else { quota };
            if retained <= target {
                self.pruning = false;
            }
            let classes = self.count_classes();
            let candidate = self
                .parents
                .iter()
                .filter(|(_, p)| {
                    if p.state != State::Retained {
                        return false;
                    }
                    if self.closing || p.dedicated || self.cfg.strategy == Strategy::Immediate {
                        return true;
                    }
                    if self.cfg.strategy == Strategy::Fixed || !periodic || general >= cap {
                        return false;
                    }
                    let (ttl, min) = self.timers(p.key);
                    let age = self.now - p.empty_at;
                    let class_over = classes[&p.key] > self.class_limit(p.key);
                    // Elevated 64 MiB and Critical have an immediate target.
                    if age < min {
                        return false;
                    }
                    let beyond = retained > target || class_over || urgent;
                    let floor = self.cfg.warm_floor
                        && self.cfg.strategy == Strategy::Adaptive
                        && pressure == Pressure::Normal
                        && classes[&p.key] == 1
                        && p.key.class == Class::Dynamic;
                    let protected = self.cfg.strategy == Strategy::WorkingSet
                        && pressure == Pressure::Normal
                        && p.protect_until > self.now;
                    beyond || (!floor && !protected && age >= ttl)
                })
                .max_by_key(|&(&id, p)| {
                    let weight = self.victim_weight(p);
                    (
                        p.dedicated,
                        if pressure == Pressure::Normal {
                            0
                        } else {
                            p.key.size
                        },
                        !(self.cfg.strategy == Strategy::WorkingSet
                            && pressure == Pressure::Normal
                            && p.protect_until > self.now),
                        weight,
                        std::cmp::Reverse(id),
                    )
                })
                .map(|(&id, _)| id);
            let Some(id) = candidate else {
                break;
            };
            let p = &self.parents[&id];
            let key = p.key;
            let age = self.now - p.empty_at;
            let (ttl, min) = self.timers(key);
            let history = self.history.get(&key);
            let heat = history.map_or(0, |h| h.heat(self.now));
            let backoff = if matches!(self.cfg.strategy, Strategy::Adaptive | Strategy::WorkingSet)
            {
                self.cfg.backoff[usize::from(heat >= 384) + usize::from(heat >= 640)]
            } else {
                1
            };
            let flags = [
                (self.closing, "CLOSE"),
                (p.dedicated, "DEDICATED"),
                (self.cfg.strategy == Strategy::Immediate, "IMMEDIATE"),
                (pressure != Pressure::Normal, "PRESSURE"),
                (urgent, "ESSENTIAL_ADMISSION"),
                (retained > target, "GLOBAL_CAP"),
                (
                    classes.get(&key).copied().unwrap_or(0) > self.class_limit(key),
                    "CLASS_CAP",
                ),
                (age >= ttl, "TTL_EXPIRED"),
            ];
            let applicable = flags
                .into_iter()
                .filter_map(|(yes, label)| yes.then_some(label))
                .collect::<Vec<_>>();
            let primary = applicable.first().copied().unwrap_or("OTHER");
            let event = Eviction {
                id,
                key,
                primary,
                applicable: applicable.join("|"),
                base: self.base_limit(key),
                dynamic: self.class_limit(key),
                working: history.map_or(0, |h| h.working_set(self.now)),
                heat,
                backoff,
                age,
                min,
                ttl,
                pressure,
                margin: self.margin().unwrap_or(0),
                quota,
                target,
                retained,
                evicting: self.stats().evicting,
                debt: self.stats().unreconciled,
                protected: self.cfg.strategy == Strategy::WorkingSet
                    && pressure == Pressure::Normal
                    && p.protect_until > self.now,
                competing_classes: classes.len(),
                weight: self.victim_weight(p),
            };
            let p = self.parents.get_mut(&id).expect("selected");
            p.eviction = Some(event);
            self.counts.close_evictions += u64::from(self.closing);
            general += usize::from(!p.dedicated);
            p.state = State::Evicting;
            victims.push(id);
        }
        victims
    }
    pub fn decision(&self, id: Id) -> Option<&Eviction> {
        self.parents.get(&id)?.eviction.as_ref()
    }
    pub fn target(&self) -> u64 {
        let q = self.quota();
        if self.pruning { q * 7 / 10 } else { q }
    }
    pub fn excess(&self) -> u64 {
        self.stats().retained.saturating_sub(self.quota())
    }
    pub fn release(&mut self, id: Id, result: Outcome) -> Result<(), Error> {
        let p = self.parents.get_mut(&id).ok_or(Error::Unknown)?;
        if p.state != State::Evicting || !p.members.is_empty() {
            return Err(Error::Unsafe);
        }
        match result {
            Outcome::Ambiguous => {
                p.state = State::Quarantined;
                self.frozen = true;
            }
            Outcome::Rejected => {
                p.state = State::Retained;
            }
            Outcome::Confirmed => {
                self.debt.insert((self.now, id), p.key.size);
                self.counts.free += 1;
                if !p.dedicated {
                    let h = self.history.entry(p.key).or_default();
                    h.last_release = Some(self.now);
                    if p.eviction.as_ref().is_some_and(|e| e.primary != "CLOSE") {
                        h.prune_releases(self.now);
                        if h.releases.len() == 64 {
                            h.releases.pop_front();
                        }
                        h.releases.push_back(self.now);
                    }
                }
                p.state = State::Released;
                p.pool = None;
            }
        }
        Ok(())
    }
    pub fn counts(&self) -> &Counts {
        &self.counts
    }
    pub fn stats(&self) -> Stats {
        let mut s = Stats::default();
        for p in self.parents.values() {
            if p.state == State::Released {
                s.terminal_records += 1;
                continue;
            }
            s.active_records += 1;
            if p.state == State::Pending {
                s.pending += p.key.size;
                continue;
            }
            s.committed += p.key.size;
            if p.dedicated {
                s.dedicated += p.key.size;
            }
            match p.state {
                State::Retained if !p.dedicated => {
                    s.retained += p.key.size;
                    s.retained_parents += 1;
                }
                State::Evicting => {
                    s.evicting += p.key.size;
                    s.evicting_parents += 1;
                }
                State::Quarantined => {
                    s.quarantined += p.key.size;
                    s.quarantined_parents += 1;
                }
                _ => {}
            }
            if let Some(pool) = &p.pool {
                let m = pool.stats();
                s.free += m.available;
                s.external += m.external;
                s.largest = s.largest.max(m.largest);
            } else if p.members.is_empty() {
                s.free += p.key.size;
            }
            for id in &p.members {
                let r = &self.resources[id];
                s.payload += r.payload;
                s.occupied += r.occupied;
                if r.fence.is_some() {
                    s.retired += r.occupied;
                }
            }
        }
        s.padding = s.occupied - s.payload;
        s.resources = self.resources.len();
        s.unreconciled = self.debt.values().sum();
        s
    }
    pub fn verify(&self) -> Result<(), Error> {
        let s = self.stats();
        if self.parents.len() > self.cfg.max_records
            || self
                .debt
                .keys()
                .any(|&(_, id)| self.state(id) != Some(State::Released))
            || s.committed != s.occupied + s.free
            || s.retired > s.occupied
            || s.payload + s.padding != s.occupied
            || s.pending + s.committed + s.unreconciled != self.ledger_charge()
        {
            return Err(Error::Unsafe);
        }
        for (&id, p) in &self.parents {
            if matches!(p.state, State::Retained | State::Released | State::Evicting)
                && !p.members.is_empty()
            {
                return Err(Error::Unsafe);
            }
            if let Some(pool) = &p.pool {
                pool.verify().map_err(|_| Error::Unsafe)?;
                if pool.stats().active != p.members.len() {
                    return Err(Error::Unsafe);
                }
            }
            if p.members
                .iter()
                .any(|id2| self.resources.get(id2).is_none_or(|r| r.parent != id))
            {
                return Err(Error::Unsafe);
            }
        }
        if self
            .parents
            .values()
            .map(|p| p.members.len())
            .sum::<usize>()
            != s.resources
        {
            return Err(Error::Unsafe);
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests;
