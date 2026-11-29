#![forbid(unsafe_code)]

mod staging;

use memory_pool::{Fit, Pool};
use pool_retention_refined::{
    Class, Config, Engine, Evidence, Key, MIB, Outcome, RequestResult, Strategy,
};
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::time::{Duration, Instant};
use vram_policy::{Decision, Policy, Pressure, Sample};
use vram_reservations::{Manager, Pending, Request, ReservationId, Snapshot, bytes_to_mib_ceil};

pub use staging::{SLAB_BYTES, SLAB_COUNT, SlabbedStagingRing};

pub const VRAM_TTL: Duration = Duration::from_millis(500);
const AC_TTL: Duration = Duration::from_millis(1500);
const BASE_BYTES: u64 = 16 * MIB;
const COPY_BYTES: u64 = MIB;
const WINDOW: usize = 2;

#[derive(Debug)]
pub enum Error {
    Retention(pool_retention_refined::Error),
    Reservation(vram_reservations::Error),
    Pool(memory_pool::Error),
    Io(io::Error),
    Protocol,
}

impl From<pool_retention_refined::Error> for Error {
    fn from(error: pool_retention_refined::Error) -> Self {
        Self::Retention(error)
    }
}
impl From<vram_reservations::Error> for Error {
    fn from(error: vram_reservations::Error) -> Self {
        Self::Reservation(error)
    }
}
impl From<memory_pool::Error> for Error {
    fn from(error: memory_pool::Error) -> Self {
        Self::Pool(error)
    }
}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    P0,
    P1,
    P2,
}

impl Priority {
    fn parent(self) -> Key {
        let transient = self == Self::P2;
        Key {
            size: if transient { SLAB_BYTES } else { BASE_BYTES },
            kind: 0, // Linear Vulkan buffers. Optimal images have their own pool.
            heap: 0,
            class: if transient {
                Class::Transient
            } else {
                Class::Persistent
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timelines {
    pub transfer: u64,
    pub graphics: u64,
}

impl Timelines {
    fn covers(self, last: Self) -> bool {
        self.transfer >= last.transfer && self.graphics >= last.graphics
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueFamilies {
    pub transfer: u32,
    pub graphics: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingAcquire {
    pub from: u32,
    pub to: u32,
    pub wait_transfer: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Upload {
    pub priority: Priority,
    pub slab: usize,
    pub parent: u64,
    pub parent_bytes: u64,
    pub offset: u64,
}

#[derive(Debug)]
pub struct FrameBatch {
    pub last_use: Timelines,
    pub acquire: Option<PendingAcquire>,
    pub uploads: Vec<Upload>,
}

pub trait Backend {
    /// Enqueue one complete frame. A transport failure is fatal and may mean partial dispatch.
    fn submit_frame_batch(&mut self, batch: &FrameBatch) -> io::Result<()>;
    fn release_parent(&mut self, parent: u64) -> io::Result<()>;
}

#[derive(Clone, Copy)]
pub struct ImageRequirements {
    pub bytes: u64,
    pub alignment: u64,
    pub memory_type: u32,
}

#[derive(Clone, Copy)]
pub struct ImagePlacement {
    pub parent: usize,
    pub offset: u64,
    pub memory_type: u32,
}

pub struct Targets {
    pub images: [ImagePlacement; 2],
    pub committed: u64,
}

impl Targets {
    pub fn place([color, depth]: [ImageRequirements; 2]) -> Result<Self, Error> {
        let mut pool = Pool::new(Fit::Best, BASE_BYTES, 2, 1)?;
        let first = pool.allocate(color.bytes, color.alignment)?;
        let (second, parent) = if color.memory_type == depth.memory_type {
            let region = pool.allocate(depth.bytes, depth.alignment)?;
            (region, usize::from(region.parent != first.parent))
        } else {
            let mut separate = Pool::new(Fit::Best, BASE_BYTES, 1, 1)?;
            (separate.allocate(depth.bytes, depth.alignment)?, 1)
        };
        Ok(Self {
            images: [
                ImagePlacement {
                    parent: 0,
                    offset: first.offset,
                    memory_type: color.memory_type,
                },
                ImagePlacement {
                    parent,
                    offset: second.offset,
                    memory_type: depth.memory_type,
                },
            ],
            committed: (1 + parent as u64) * BASE_BYTES,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Retired {
    pub batch: u64,
    pub cancelled_p2: bool,
}

struct Placement {
    resource: u64,
    upload: Upload,
}

struct Flight {
    evidence: Evidence,
    last_use: Timelines,
    resources: Vec<u64>,
    reservations: Vec<ReservationId>,
    has_p2: bool,
    cancelled_p2: bool,
}

pub struct Coordinator {
    start: Instant,
    families: QueueFamilies,
    upload_span: u64,
    alignment: u64,
    retention: Engine,
    manager: Manager,
    policy: Policy,
    budget: Option<(Instant, Decision, u64)>,
    safety: Option<Instant>,
    static_charge: u64,
    staging: SlabbedStagingRing,
    parents: BTreeSet<u64>,
    queue: VecDeque<Vec<Priority>>,
    flights: VecDeque<Flight>,
    completed: Timelines,
    last_batch: u64,
    last_resource: u64,
}

impl Coordinator {
    pub fn new(
        start: Instant,
        families: QueueFamilies,
        upload_span: u64,
        alignment: u64,
    ) -> Result<Self, Error> {
        if !(COPY_BYTES..=SLAB_BYTES).contains(&upload_span) || !alignment.is_power_of_two() {
            return Err(Error::Protocol);
        }
        let mut retention = Engine::new(Config {
            strategy: Strategy::WorkingSet,
            fit: Fit::Best,
            segregate: true,
            warm_floor: true,
            backoff: [1, 2, 3],
            max_parents: 8,
            max_records: 32,
            max_resources: SLAB_COUNT,
        })?;
        retention.bind_owner(1, 1)?;
        Ok(Self {
            start,
            families,
            upload_span,
            alignment,
            retention,
            manager: Manager::with_limits(VRAM_TTL, 64)?,
            policy: Policy::default(),
            budget: None,
            safety: None,
            static_charge: 0,
            staging: SlabbedStagingRing::default(),
            parents: BTreeSet::new(),
            queue: VecDeque::new(),
            flights: VecDeque::new(),
            completed: Timelines::default(),
            last_batch: 0,
            last_resource: 0,
        })
    }

    fn millis(&self, now: Instant) -> Result<u64, Error> {
        now.checked_duration_since(self.start)
            .and_then(|time| u64::try_from(time.as_millis()).ok())
            .ok_or(Error::Protocol)
    }

    pub fn publish_budget(&mut self, now: Instant, sample: Snapshot) -> Result<(), Error> {
        if self
            .budget
            .is_none_or(|(at, _, _)| now.duration_since(at) > VRAM_TTL)
        {
            self.policy = Policy::default();
        }
        self.budget = None;
        let captured = self.millis(sample.captured_at)?;
        self.retention.time(self.millis(now)?)?;
        self.manager.publish_at(sample, &[], now)?;
        let mut usage = Sample {
            budget_mib: sample.budget_bytes / MIB,
            usage_mib: bytes_to_mib_ceil(sample.local_used_bytes),
            global_mib: bytes_to_mib_ceil(sample.global_used_bytes),
            pending_mib: bytes_to_mib_ceil(self.static_charge),
        };
        self.retention
            .snapshot(sample.generation, captured, usage)?;
        let committed = self.retention.stats().committed;
        usage.pending_mib += bytes_to_mib_ceil(committed);
        let decision = self.policy.update(usage).map_err(|_| Error::Protocol)?;
        self.budget = Some((sample.captured_at, decision, committed));
        if decision.pressure != Pressure::Normal {
            self.cancel_p2();
        }
        Ok(())
    }

    pub fn safety_sample(&mut self, online_at: Option<Instant>) {
        self.safety = online_at;
    }

    fn decision(&self, now: Instant) -> Option<Decision> {
        let (at, mut decision, committed) = self.budget?;
        let growth = self.retention.stats().committed.saturating_sub(committed);
        decision.headroom.effective_mib = decision
            .headroom
            .effective_mib
            .saturating_sub(bytes_to_mib_ceil(growth));
        (now.checked_duration_since(at)? <= VRAM_TTL
            && now.checked_duration_since(self.safety?)? <= AC_TTL)
            .then_some(decision)
    }

    pub fn reserve_targets(&mut self, now: Instant, targets: &Targets) -> Result<bool, Error> {
        let charge = targets.committed + SLAB_COUNT as u64 * SLAB_BYTES;
        if self.static_charge != 0 {
            return Err(Error::Protocol);
        }
        if !self
            .decision(now)
            .is_some_and(|d| d.allow_required(charge / MIB))
        {
            return Ok(false);
        }
        match self.manager.reserve_at(Request::Essential, charge, now) {
            Ok(reservation) => {
                self.manager.confirm(reservation.id())?;
                // The owner allocates these pools once. Carry the conservative charge through
                // future budget publications, including the window before the driver sees it.
                self.static_charge = charge;
                self.budget = None;
                Ok(true)
            }
            Err(
                vram_reservations::Error::InsufficientMargin | vram_reservations::Error::Expired,
            ) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn enqueue(&mut self, mut priorities: Vec<Priority>) -> bool {
        if self.queue.len() == WINDOW
            || priorities.is_empty()
            || priorities.len() > SLAB_COUNT / WINDOW
        {
            return false;
        }
        priorities.sort_unstable();
        self.queue.push_back(priorities);
        true
    }

    pub fn in_flight(&self) -> usize {
        self.flights.len()
    }

    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    pub fn quarantine_slab(&mut self, slab: usize) -> bool {
        self.staging.quarantine(slab)
    }

    fn cancel_p2(&mut self) {
        for frame in &mut self.queue {
            frame.retain(|&priority| priority != Priority::P2);
        }
        self.queue.retain(|frame| !frame.is_empty());
        for flight in &mut self.flights {
            // Work already submitted to Vulkan can finish, but its optional result is discarded.
            flight.cancelled_p2 |= flight.has_p2;
        }
    }

    pub fn advance(
        &mut self,
        now: Instant,
        completed: Timelines,
        backend: &mut impl Backend,
    ) -> Result<Vec<Retired>, Error> {
        if !completed.covers(self.completed)
            || completed.transfer > self.last_batch
            || completed.graphics > self.last_batch
        {
            return Err(Error::Protocol);
        }
        self.retention.time(self.millis(now)?)?;
        let decision = self.decision(now);
        if decision.is_none_or(|d| d.pressure != Pressure::Normal) {
            self.cancel_p2();
        }
        self.completed = completed;
        self.staging.complete(completed.transfer);
        let mut retired = Vec::new();
        while self
            .flights
            .front()
            .is_some_and(|flight| completed.covers(flight.last_use))
        {
            let flight = self.flights.pop_front().expect("completed front");
            self.retention.observe_completion(flight.evidence)?;
            for resource in flight.resources {
                self.retention.destroyed(resource)?;
            }
            for reservation in flight.reservations {
                self.manager.release(reservation)?;
            }
            retired.push(Retired {
                batch: flight.evidence.batch,
                cancelled_p2: flight.cancelled_p2,
            });
        }
        self.maintain(backend)?;
        while self.flights.len() < WINDOW && !self.queue.is_empty() {
            let Some(decision) = self.decision(now) else {
                break;
            };
            if !self.try_submit(now, decision, backend)? {
                break;
            }
            self.queue.pop_front();
        }
        Ok(retired)
    }

    pub fn close(&mut self, backend: &mut impl Backend) -> Result<(), Error> {
        if !self.flights.is_empty() {
            return Err(Error::Protocol);
        }
        self.queue.clear();
        self.retention.close();
        self.maintain(backend)
    }

    fn maintain(&mut self, backend: &mut impl Backend) -> Result<(), Error> {
        for parent in self.retention.maintenance() {
            if self.parents.remove(&parent) {
                backend.release_parent(parent)?;
            }
            self.retention.release(parent, Outcome::Confirmed)?;
        }
        Ok(())
    }

    fn place(&mut self, priority: Priority, slab: usize) -> Result<Placement, Error> {
        self.last_resource = self.last_resource.checked_add(1).ok_or(Error::Protocol)?;
        let resource = self.last_resource;
        let key = priority.parent();
        if let RequestResult::Allocate(parent) =
            self.retention
                .request(resource, key, self.upload_span, self.alignment, false)?
        {
            self.retention.allocation(parent, Outcome::Confirmed)?;
        }
        let parent = self.retention.parent_of(resource).ok_or(Error::Protocol)?;
        let region = self.retention.region(resource).ok_or(Error::Protocol)?;
        Ok(Placement {
            resource,
            upload: Upload {
                priority,
                slab,
                parent,
                parent_bytes: key.size,
                offset: region.offset,
            },
        })
    }

    fn try_submit(
        &mut self,
        now: Instant,
        decision: Decision,
        backend: &mut impl Backend,
    ) -> Result<bool, Error> {
        let frame = self.queue[0].clone();
        let mut placements: Vec<Placement> = Vec::new();
        let mut reservations: Vec<Pending> = Vec::new();
        let mut new_parents = BTreeSet::new();
        let mut charged_mib = 0;
        for priority in frame {
            match self.try_upload(priority, now, decision, &mut new_parents, &mut charged_mib) {
                Ok(Some((placement, reservation))) => {
                    placements.push(placement);
                    reservations.push(reservation);
                }
                Ok(None) if priority == Priority::P2 => {}
                blocked => {
                    for placement in placements {
                        self.staging.rollback(&[placement.upload.slab]);
                        self.retention.discard_unsubmitted(placement.resource)?;
                    }
                    return blocked.map(|_| false);
                }
            }
        }
        if placements.is_empty() {
            return Ok(true);
        }

        let batch = self.last_batch.checked_add(1).ok_or(Error::Protocol)?;
        let last_use = Timelines {
            transfer: batch,
            graphics: batch,
        };
        let evidence = Evidence {
            owner: 1,
            generation: 1,
            batch,
            queue: 0,
            fence: batch,
        };
        let resources: Vec<_> = placements.iter().map(|p| p.resource).collect();
        let uploads: Vec<_> = placements.into_iter().map(|p| p.upload).collect();
        let slabs: Vec<_> = uploads.iter().map(|u| u.slab).collect();
        let has_p2 = uploads.iter().any(|u| u.priority == Priority::P2);
        let acquire =
            (self.families.transfer != self.families.graphics).then_some(PendingAcquire {
                from: self.families.transfer,
                to: self.families.graphics,
                wait_transfer: batch,
            });

        self.retention.prepare_batch(evidence, &resources)?;
        self.retention.sent(evidence)?;
        self.staging.submitted(&slabs, last_use.transfer);
        self.parents.extend(new_parents);
        let ids = reservations.iter().map(Pending::id).collect::<Vec<_>>();
        for &id in &ids {
            self.manager.confirm(id)?;
        }
        self.flights.push_back(Flight {
            evidence,
            last_use,
            resources,
            reservations: ids,
            has_p2,
            cancelled_p2: false,
        });
        self.last_batch = batch;
        backend.submit_frame_batch(&FrameBatch {
            last_use,
            acquire,
            uploads,
        })?;
        Ok(true)
    }

    fn try_upload(
        &mut self,
        priority: Priority,
        now: Instant,
        decision: Decision,
        new_parents: &mut BTreeSet<u64>,
        charged_mib: &mut u64,
    ) -> Result<Option<(Placement, Pending)>, Error> {
        let Some(slabs) = self.staging.try_hold(1) else {
            return Ok(None);
        };
        let placement = match self.place(priority, slabs[0]) {
            Ok(placement) => placement,
            Err(error) => {
                self.staging.rollback(&slabs);
                return match error {
                    Error::Retention(
                        pool_retention_refined::Error::Capacity
                        | pool_retention_refined::Error::Stale,
                    ) => Ok(None),
                    _ => Err(error),
                };
            }
        };
        let upload = placement.upload;
        let new = !self.parents.contains(&upload.parent) && !new_parents.contains(&upload.parent);
        let charge = self.upload_span + if new { upload.parent_bytes } else { 0 };
        let optional = priority == Priority::P2;
        let kind = if optional {
            Request::Optional
        } else {
            Request::Essential
        };
        let total = *charged_mib + bytes_to_mib_ceil(charge);
        let fits = if optional {
            decision.allow_optional(total)
        } else {
            decision.allow_required(total)
        };
        let reserve = if fits {
            self.manager.reserve_at(kind, charge, now)
        } else {
            Err(vram_reservations::Error::InsufficientMargin)
        };
        match reserve {
            Ok(reservation) => {
                *charged_mib = total;
                if new {
                    new_parents.insert(upload.parent);
                }
                Ok(Some((placement, reservation)))
            }
            Err(error) => {
                self.staging.rollback(&slabs);
                self.retention.discard_unsubmitted(placement.resource)?;
                match error {
                    vram_reservations::Error::InsufficientMargin
                    | vram_reservations::Error::OptionalDenied
                    | vram_reservations::Error::Expired => Ok(None),
                    _ => Err(error.into()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
