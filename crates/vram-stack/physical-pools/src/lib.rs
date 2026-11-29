#![forbid(unsafe_code)]
use pool_vulkan_adapter::{Adapter, Allocation, Life, Queue, Requirements};
use std::collections::{BTreeMap, BTreeSet};

pub type Result<T> = std::result::Result<T, String>;
pub fn require(ok: bool, msg: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(msg.into()) }
}
pub fn err(e: impl std::fmt::Debug) -> String {
    format!("{e:?}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub owner: u64,
    pub generation: u64,
    pub queue: u64,
    pub batch: u64,
    pub fence: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Prepared,
    Submitted,
    Finished,
}
struct Resource {
    allocation: Allocation,
    bound: bool,
    destroyed: bool,
}
pub struct Protocol {
    adapter: Adapter,
    resources: BTreeMap<u64, Resource>,
    queue: Queue,
    owner: u64,
    generation: u64,
    next: u64,
    batch: Option<(Key, Stage)>,
    poisoned: bool,
}
impl Protocol {
    pub fn new(adapter: Adapter, owner: u64, generation: u64) -> Result<Self> {
        let queue = adapter.queue(0).map_err(err)?;
        Ok(Self {
            adapter,
            resources: BTreeMap::new(),
            queue,
            owner,
            generation,
            next: 0,
            batch: None,
            poisoned: false,
        })
    }
    fn ready(&self) -> Result<()> {
        require(!self.poisoned, "owner quarantined")
    }
    pub fn insert(&mut self, r: Requirements) -> Result<Allocation> {
        self.ready()?;
        require(
            r.owner == self.owner && !self.resources.contains_key(&r.resource),
            "owner or resource identity",
        )?;
        let a = self.adapter.allocate(r).map_err(err)?;
        self.resources.insert(
            r.resource,
            Resource {
                allocation: a,
                bound: false,
                destroyed: false,
            },
        );
        Ok(a)
    }
    pub fn bind(&mut self, r: u64) -> Result<()> {
        self.ready()?;
        let x = self.resources.get_mut(&r).ok_or("unknown resource")?;
        require(!x.bound && !x.destroyed, "duplicate binding")?;
        x.bound = true;
        Ok(())
    }
    pub fn prepare(&mut self, ids: &[u64]) -> Result<Key> {
        self.ready()?;
        require(
            self.batch.is_none() && !ids.is_empty(),
            "single in-flight batch required",
        )?;
        let mut uses = Vec::new();
        let mut seen = BTreeSet::new();
        for r in ids {
            let x = self.resources.get(r).ok_or("unknown resource")?;
            require(
                seen.insert(r) && x.bound && !x.destroyed,
                "invalid batch resource",
            )?;
            uses.push((x.allocation.id, self.owner));
        }
        let value = self.next.checked_add(1).ok_or("batch overflow")?;
        self.adapter.submit(self.queue, value, &uses).map_err(err)?;
        self.next = value;
        let key = Key {
            owner: self.owner,
            generation: self.generation,
            queue: 0,
            batch: value,
            fence: value,
        };
        self.batch = Some((key, Stage::Prepared));
        Ok(key)
    }
    fn advance(&mut self, key: Key, from: Stage, to: Stage) -> Result<()> {
        self.ready()?;
        require(
            self.batch == Some((key, from)),
            "unmatched or out-of-order owner evidence",
        )?;
        self.batch = Some((key, to));
        Ok(())
    }
    // These entry points consume evidence from the private, supervised owner pipe.
    // Any unexpected reply is fatal at the transport boundary.
    pub fn sent(&mut self, k: Key) -> Result<()> {
        self.advance(k, Stage::Prepared, Stage::Submitted)
    }
    pub fn completed(&mut self, k: Key) -> Result<()> {
        self.advance(k, Stage::Submitted, Stage::Finished)?;
        self.adapter.complete(self.queue, k.batch).map_err(err)
    }
    pub fn consumed(&mut self, k: Key) -> Result<()> {
        self.ready()?;
        require(
            self.batch == Some((k, Stage::Finished)),
            "fence not consumed",
        )?;
        self.batch = None;
        Ok(())
    }
    pub fn retire(&mut self, r: u64) -> Result<()> {
        self.ready()?;
        let x = self.resources.get(&r).ok_or("unknown resource")?;
        self.adapter
            .retire(x.allocation.id, self.owner)
            .map_err(err)
    }
    pub fn may_destroy(&self, r: u64) -> Result<()> {
        self.ready()?;
        let x = self.resources.get(&r).ok_or("unknown resource")?;
        require(
            !x.destroyed && self.adapter.state(x.allocation.id).map_err(err)? == Life::Reclaimable,
            "resource not reclaimable",
        )
    }
    pub fn destroyed(&mut self, r: u64) -> Result<()> {
        self.may_destroy(r)?;
        self.resources.get_mut(&r).expect("validated").destroyed = true;
        Ok(())
    }
    pub fn reclaim(&mut self, r: u64) -> Result<()> {
        self.ready()?;
        let x = self.resources.get(&r).ok_or("unknown resource")?;
        require(x.destroyed, "missing destruction evidence")?;
        self.adapter
            .reclaim(x.allocation.id, self.owner)
            .map_err(err)?;
        self.adapter
            .forget(x.allocation.id, self.owner)
            .map_err(err)?;
        self.resources.remove(&r);
        Ok(())
    }
    pub fn remove_parent(&mut self, p: pool_vulkan_adapter::BlockId) -> Result<()> {
        self.ready()?;
        self.adapter.remove_parent(p).map_err(err)
    }
    pub fn quarantine(&mut self) {
        self.poisoned = true;
        let _ = self.adapter.lose_queue(self.queue);
    }
    pub fn metadata(&self) -> pool_vulkan_adapter::Metadata {
        self.adapter.metadata()
    }
    pub fn verify(&self) -> Result<()> {
        self.adapter.verify().map_err(err)
    }
}
#[cfg(test)]
mod tests;
