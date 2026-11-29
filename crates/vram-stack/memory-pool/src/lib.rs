#![forbid(unsafe_code)]
//! CPU model. A parent contributes its capacity once. Offsets and alignments are
//! relative to its origin. Owners retain empty parents until explicit removal.
//! Share one Pool through a mutex to serialize placement and release.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    First,
    Best,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Configuration,
    Size,
    Alignment,
    Overflow,
    Capacity,
    UnknownParent,
    UnknownAllocation,
    Busy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ParentId {
    pool: u64,
    serial: u64,
}
impl ParentId {
    pub fn serial(self) -> u64 {
        self.serial
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AllocationId {
    pool: u64,
    serial: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub id: AllocationId,
    pub parent: ParentId,
    pub offset: u64,
    pub requested: u64,
    pub occupied: u64,
    pub alignment: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub committed: u64,
    pub payload: u64,
    pub occupied: u64,
    pub available: u64,
    pub internal: u64,
    pub external: u64,
    pub largest: u64,
    pub parents: usize,
    pub active: usize,
}
struct Parent {
    free: BTreeMap<u64, u64>,
    children: usize,
}

pub struct Pool {
    strategy: Fit,
    size: u64,
    max_parents: usize,
    quantum: u64,
    scope: u64,
    parent_seq: u64,
    allocation_seq: u64,
    parents: BTreeMap<ParentId, Parent>,
    active: BTreeMap<AllocationId, Region>,
}

fn align_up(value: u64, align: u64) -> Option<u64> {
    // Only the actual padding is added. An already aligned value near MAX remains valid.
    value.checked_add(value.wrapping_neg() & (align - 1))
}

#[derive(Clone, Copy)]
struct Candidate {
    parent: ParentId,
    start: u64,
    len: u64,
    aligned: u64,
}

impl Pool {
    pub fn new(strategy: Fit, size: u64, max_parents: usize, quantum: u64) -> Result<Self, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if size == 0
            || max_parents == 0
            || !quantum.is_power_of_two()
            || !size.is_multiple_of(quantum)
        {
            return Err(Error::Configuration);
        }
        size.checked_mul(u64::try_from(max_parents).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)?;
        let scope = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
            .map_err(|_| Error::Overflow)?;
        Ok(Self {
            strategy,
            size,
            max_parents,
            quantum,
            scope,
            parent_seq: 0,
            allocation_seq: 0,
            parents: BTreeMap::new(),
            active: BTreeMap::new(),
        })
    }

    /// Model the charge for a previously acquired parent, or use lazy growth in allocate.
    pub fn add_parent(&mut self) -> Result<ParentId, Error> {
        if self.parents.len() >= self.max_parents {
            return Err(Error::Capacity);
        }
        let serial = self.parent_seq.checked_add(1).ok_or(Error::Overflow)?;
        let id = ParentId {
            pool: self.scope,
            serial,
        };
        self.parents.insert(
            id,
            Parent {
                free: BTreeMap::from([(0, self.size)]),
                children: 0,
            },
        );
        self.parent_seq = serial;
        Ok(id)
    }
    pub fn remove_parent(&mut self, id: ParentId) -> Result<(), Error> {
        let parent = self.parents.get(&id).ok_or(Error::UnknownParent)?;
        if parent.children != 0 {
            return Err(Error::Busy);
        }
        self.parents.remove(&id);
        Ok(())
    }
    pub fn parents(&self) -> impl Iterator<Item = ParentId> + '_ {
        self.parents.keys().copied()
    }

    fn candidate(&self, bytes: u64, align: u64) -> Option<Candidate> {
        let mut best: Option<Candidate> = None;
        for (&parent, block) in &self.parents {
            for (&start, &len) in &block.free {
                let Some(aligned) = align_up(start, align) else {
                    continue;
                };
                if aligned - start > len || bytes > len - (aligned - start) {
                    continue;
                }
                let c = Candidate {
                    parent,
                    start,
                    len,
                    aligned,
                };
                if self.strategy == Fit::First {
                    return Some(c);
                }
                // Smallest fitting source span; ties retain parent then offset order.
                if best.is_none_or(|b| len < b.len) {
                    best = Some(c);
                }
                if len == bytes {
                    return best;
                }
            }
        }
        best
    }
    pub fn allocate(&mut self, bytes: u64, align: u64) -> Result<Region, Error> {
        if bytes == 0 {
            return Err(Error::Size);
        }
        if !align.is_power_of_two() {
            return Err(Error::Alignment);
        }
        let occupied = align_up(bytes, self.quantum).ok_or(Error::Overflow)?;
        if occupied > self.size {
            return Err(Error::Capacity);
        }
        let serial = self.allocation_seq.checked_add(1).ok_or(Error::Overflow)?;
        let c = match self.candidate(occupied, align) {
            Some(c) => c,
            None => Candidate {
                parent: self.add_parent()?,
                start: 0,
                len: self.size,
                aligned: 0,
            },
        };
        let block = self
            .parents
            .get_mut(&c.parent)
            .expect("selected parent exists");
        // candidate proved the half-open range fits, and every parent fits u64.
        let end = c.aligned + occupied;
        let limit = c.start + c.len;
        block.free.remove(&c.start);
        if c.aligned > c.start {
            block.free.insert(c.start, c.aligned - c.start);
        }
        if end < limit {
            block.free.insert(end, limit - end);
        }
        block.children += 1;
        let id = AllocationId {
            pool: self.scope,
            serial,
        };
        let region = Region {
            id,
            parent: c.parent,
            offset: c.aligned,
            requested: bytes,
            occupied,
            alignment: align,
        };
        self.active.insert(id, region);
        self.allocation_seq = serial;
        Ok(region)
    }
    /// Takes only the opaque identity; callers cannot override the recorded span.
    pub fn free(&mut self, id: AllocationId) -> Result<(), Error> {
        let r = self.active.remove(&id).ok_or(Error::UnknownAllocation)?;
        let p = self
            .parents
            .get_mut(&r.parent)
            .expect("live region owns a parent");
        let mut start = r.offset;
        let mut end = start + r.occupied;
        if let Some((&left, &len)) = p.free.range(..start).next_back()
            && left + len == start
        {
            p.free.remove(&left);
            start = left;
        }
        if let Some(len) = p.free.remove(&end) {
            end += len;
        }
        p.free.insert(start, end - start);
        p.children -= 1;
        Ok(())
    }

    pub fn stats(&self) -> Stats {
        let mut s = Stats {
            parents: self.parents.len(),
            active: self.active.len(),
            committed: self.parents.len() as u64 * self.size,
            ..Stats::default()
        };
        for r in self.active.values() {
            s.payload += r.requested;
            s.occupied += r.occupied;
        }
        s.internal = s.occupied - s.payload;
        for p in self.parents.values() {
            let sum: u64 = p.free.values().sum();
            let largest = p.free.values().copied().max().unwrap_or(0);
            s.available += sum;
            s.largest = s.largest.max(largest);
            s.external += sum - largest;
        }
        s
    }

    /// Rebuild each parent's partition from both indexes; intended for offline audits.
    pub fn verify(&self) -> Result<(), &'static str> {
        let mut by_parent: BTreeMap<ParentId, Vec<(u64, u64)>> = BTreeMap::new();
        for (&id, r) in &self.active {
            if id != r.id
                || id.pool != self.scope
                || !self.parents.contains_key(&r.parent)
                || !r.alignment.is_power_of_two()
                || !r.offset.is_multiple_of(r.alignment)
                || !r.offset.is_multiple_of(self.quantum)
                || r.requested == 0
                || align_up(r.requested, self.quantum) != Some(r.occupied)
            {
                return Err("invalid live region");
            }
            by_parent
                .entry(r.parent)
                .or_default()
                .push((r.offset, r.occupied));
        }
        for (id, p) in &self.parents {
            let mut ranges = by_parent.remove(id).unwrap_or_default();
            if ranges.len() != p.children {
                return Err("child count");
            }
            let mut prev_end = None;
            for (&start, &len) in &p.free {
                if prev_end == Some(start) {
                    return Err("unmerged free neighbours");
                }
                prev_end = start.checked_add(len);
                ranges.push((start, len));
            }
            ranges.sort_unstable();
            let mut cursor = 0;
            for (start, len) in ranges {
                if len == 0 || start != cursor {
                    return Err("partition overlap or gap");
                }
                cursor = start.checked_add(len).ok_or("end overflow")?;
            }
            if cursor != self.size {
                return Err("incomplete parent");
            }
        }
        let s = self.stats();
        if s.occupied.checked_add(s.available) != Some(s.committed)
            || s.payload + s.internal != s.occupied
            || s.largest > s.available
            || s.external > s.available
        {
            return Err("accounting mismatch");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
