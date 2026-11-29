use physical_pools::{Result, require};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Ledger {
    buffers: BTreeMap<u64, u64>,
    memory: BTreeMap<u64, u64>,
    bindings: BTreeMap<u64, u64>,
    alloc: u64,
    free: u64,
    created: u64,
    destroyed: u64,
    verified: u64,
    pub prepared: u64,
    pub sent: u64,
    completed: u64,
    consumed: u64,
    resource: u64,
    sequence: u64,
    cancelled: u64,
    sample: u64,
    pub debt: u64,
}
impl Ledger {
    pub fn request(&mut self, verb: &str, a: [u64; 5]) -> Result<()> {
        if verb == "RUN" {
            require(
                self.idle() && a[0] > self.prepared && self.bindings.contains_key(&a[1]),
                "unsafe prepare",
            )?;
            self.prepared = a[0];
            self.resource = a[1];
        }
        Ok(())
    }
    pub fn ack(&mut self, verb: &str, a: [u64; 5], v: &[u64], identity: [u64; 3]) -> Result<()> {
        let [id, bytes, _, _, _] = a;
        match verb {
            "PREP" => {
                require(
                    v.first() == Some(&id) && self.buffers.insert(id, bytes).is_none(),
                    "duplicate create receipt",
                )?;
                self.created += 1;
            }
            "ALLOC" => {
                require(
                    v == [id] && self.memory.insert(id, bytes).is_none(),
                    "duplicate allocation receipt",
                )?;
                self.alloc += 1;
            }
            "BIND" => {
                require(
                    self.buffers.contains_key(&id)
                        && self.memory.contains_key(&bytes)
                        && self.bindings.insert(id, bytes).is_none(),
                    "bad binding receipt",
                )?;
            }
            "RUN" => {
                require(
                    v.get(3) == Some(&id) && self.sent < id && id == self.prepared,
                    "invalid sent",
                )?;
                self.sent = id;
            }
            "WAIT" => {
                require(
                    v.get(3) == Some(&id) && self.sent == id && self.completed < id,
                    "invalid completion",
                )?;
                self.completed = id;
                self.verified = self
                    .verified
                    .checked_add(self.buffers[&self.resource])
                    .ok_or("readback total overflow")?;
            }
            "CONSUME" => {
                require(
                    v.get(3) == Some(&id) && self.completed == id && self.consumed < id,
                    "consume out of order",
                )?;
                self.consumed = id;
            }
            "DESTROY" | "FREE" => self.release(verb, id, v, identity)?,
            _ => {}
        }
        Ok(())
    }
    pub fn release(&mut self, verb: &str, id: u64, v: &[u64], identity: [u64; 3]) -> Result<()> {
        let [owner, generation, pid] = identity;
        require(
            v == [id, owner, generation, pid, self.sequence + 1],
            "invalid release receipt",
        )?;
        require(self.idle(), "release while a batch is unresolved")?;
        match verb {
            "DESTROY" => {
                require(self.buffers.remove(&id).is_some(), "unknown buffer")?;
                self.bindings.remove(&id);
                self.destroyed += 1;
            }
            "FREE" => {
                require(
                    !self.bindings.values().any(|&m| m == id),
                    "live binding on free",
                )?;
                let bytes = self.memory.remove(&id).ok_or("duplicate free")?;
                self.debt = self
                    .debt
                    .checked_add(bytes)
                    .ok_or("release debt overflow")?;
                self.free += 1;
            }
            _ => return Err("unknown release kind".into()),
        }
        self.sequence += 1;
        Ok(())
    }
    pub fn clean(&self, v: &[u64], identity: [u64; 3], mask: u64) -> Result<()> {
        self.physical_closed(v, identity, mask)?;
        require(self.debt == 0, "reconciliation debt remains")
    }
    pub fn physical_closed(&self, v: &[u64], identity: [u64; 3], mask: u64) -> Result<()> {
        let [owner, generation, pid] = identity;
        let expected = [
            self.alloc,
            self.free,
            self.created,
            self.destroyed,
            self.verified,
            owner,
            generation,
            pid,
            0,
            self.prepared,
            self.sent,
            self.completed,
            self.consumed,
            self.consumed,
            self.sequence,
            mask,
            0,
        ];
        // The pilot does not resume after any rejected RUN. Thus the last
        // submitted ID also counts the fences created for submitted batches.
        require(
            v == expected
                && self.memory.is_empty()
                && self.buffers.is_empty()
                && self.sent == self.completed
                && self.idle(),
            "incomplete clean receipt",
        )
    }
    pub fn idle(&self) -> bool {
        self.sent == self.consumed
            && (self.prepared == self.sent || self.prepared == self.cancelled)
    }
    pub fn prepare_retract(&mut self, batch: u64) -> Result<()> {
        require(
            self.idle() && batch > self.prepared,
            "invalid unissued reservation",
        )?;
        self.prepared = batch;
        Ok(())
    }
    pub fn cancel(&mut self, batch: u64) -> Result<()> {
        require(
            self.prepared == batch
                && self.sent < batch
                && self.cancelled < batch
                && self.sent == self.consumed,
            "cancellation for non-prepared batch",
        )?;
        self.cancelled = batch;
        Ok(())
    }
    pub fn captured(&mut self, seq: u64, live: u64) -> Result<()> {
        let charged = self
            .memory
            .values()
            .try_fold(0u64, |a, &v| a.checked_add(v))
            .ok_or("ledger byte overflow")?;
        require(
            self.idle() && seq > self.sample && charged == live,
            "unmatched reconciliation capture",
        )?;
        self.sample = seq;
        self.debt = 0;
        println!("RECONCILED_CAPTURE {seq} live={live}");
        Ok(())
    }
    pub fn remaining(&self) -> (usize, usize) {
        (self.buffers.len(), self.memory.len())
    }
}
