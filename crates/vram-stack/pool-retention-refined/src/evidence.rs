//! CPU evidence adapter using the identity tuple of the sealed physical protocol.
//! The simulated owner is trusted to emit receipts. A physical owner must be the
//! only producer of receipts on its authenticated transport (H-007).
use crate::Error;
pub use physical_pools::Key as Evidence;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Gate {
    session: Option<(u64, u64)>,
    pending: BTreeMap<u64, (Evidence, bool)>,
    last: u64,
}
impl Gate {
    pub fn bind(&mut self, owner: u64, generation: u64) -> Result<(), Error> {
        if owner == 0 || generation == 0 || self.session.is_some() {
            return Err(Error::Invalid);
        }
        self.session = Some((owner, generation));
        Ok(())
    }
    pub fn prepare(&mut self, k: Evidence) -> Result<(), Error> {
        if self.session != Some((k.owner, k.generation))
            || k.queue != 0
            || k.fence != k.batch
            || k.batch <= self.last
        {
            return Err(Error::Order);
        }
        self.pending.insert(k.batch, (k, false));
        self.last = k.batch;
        Ok(())
    }
    pub fn sent(&mut self, k: Evidence) -> Result<(), Error> {
        if self.pending.get(&k.batch) != Some(&(k, false)) {
            return Err(Error::Order);
        }
        self.pending.insert(k.batch, (k, true));
        Ok(())
    }
    pub fn done(&mut self, k: Evidence) -> Result<(), Error> {
        if self.pending.first_key_value().map(|(_, v)| v) != Some(&(k, true)) {
            return Err(Error::Order);
        }
        self.pending.pop_first();
        Ok(())
    }
}
