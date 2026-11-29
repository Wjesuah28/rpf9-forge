pub const SLAB_BYTES: u64 = 4 << 20;
pub const SLAB_COUNT: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Use {
    #[default]
    Idle,
    Held,
    Submitted(u64),
}

#[derive(Clone, Copy, Debug, Default)]
struct Slab {
    usage: Use,
    quarantined: bool,
}

#[derive(Default)]
pub struct SlabbedStagingRing {
    slabs: [Slab; SLAB_COUNT],
    next: usize,
}

impl SlabbedStagingRing {
    pub fn try_hold(&mut self, count: usize) -> Option<Vec<usize>> {
        let ids: Vec<_> = (0..SLAB_COUNT)
            .map(|i| (self.next + i) % SLAB_COUNT)
            .filter(|&i| !self.slabs[i].quarantined && self.slabs[i].usage == Use::Idle)
            .take(count)
            .collect();
        if ids.len() != count {
            return None;
        }
        for &id in &ids {
            self.slabs[id].usage = Use::Held;
            self.next = (id + 1) % SLAB_COUNT;
        }
        Some(ids)
    }

    pub(crate) fn rollback(&mut self, ids: &[usize]) {
        for &id in ids {
            debug_assert_eq!(self.slabs[id].usage, Use::Held);
            self.slabs[id].usage = Use::Idle;
        }
    }

    pub(crate) fn submitted(&mut self, ids: &[usize], transfer: u64) {
        for &id in ids {
            debug_assert_eq!(self.slabs[id].usage, Use::Held);
            self.slabs[id].usage = Use::Submitted(transfer);
        }
    }

    pub fn complete(&mut self, transfer: u64) {
        for slab in &mut self.slabs {
            if matches!(slab.usage, Use::Submitted(last) if last <= transfer) {
                slab.usage = Use::Idle;
            }
        }
    }

    pub fn quarantine(&mut self, id: usize) -> bool {
        if let Some(slab) = self.slabs.get_mut(id) {
            slab.quarantined = true;
            return true;
        }
        false
    }
}
