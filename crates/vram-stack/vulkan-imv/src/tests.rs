use super::*;

#[derive(Default)]
struct MemoryBackend {
    batches: Vec<(Timelines, Option<PendingAcquire>, Vec<Upload>)>,
    releases: Vec<u64>,
}

impl Backend for MemoryBackend {
    fn submit_frame_batch(&mut self, batch: &FrameBatch) -> io::Result<()> {
        self.batches
            .push((batch.last_use, batch.acquire, batch.uploads.clone()));
        Ok(())
    }

    fn release_parent(&mut self, parent: u64) -> io::Result<()> {
        self.releases.push(parent);
        Ok(())
    }
}

struct Lab {
    coordinator: Coordinator,
    backend: MemoryBackend,
    epoch: Instant,
    now: Instant,
    generation: u64,
}

impl Lab {
    fn new(dedicated_transfer: bool) -> Self {
        let epoch = Instant::now();
        let coordinator = Coordinator::new(
            epoch,
            QueueFamilies {
                transfer: u32::from(dedicated_transfer),
                graphics: 0,
            },
            COPY_BYTES,
            256,
        )
        .unwrap();
        let mut lab = Self {
            coordinator,
            backend: MemoryBackend::default(),
            epoch,
            now: epoch,
            generation: 0,
        };
        let targets = Targets::place(
            [ImageRequirements {
                bytes: 8 * MIB,
                alignment: 256,
                memory_type: 0,
            }; 2],
        )
        .unwrap();
        lab.coordinator.safety_sample(Some(epoch));
        lab.budget(1000);
        assert!(lab.coordinator.reserve_targets(lab.now, &targets).unwrap());
        for _ in 0..6 {
            lab.budget(1000);
        }
        lab
    }

    fn budget(&mut self, global_mib: u64) {
        self.now += Duration::from_millis(1);
        self.generation += 1;
        self.coordinator
            .publish_budget(
                self.now,
                Snapshot {
                    captured_at: self.now,
                    generation: self.generation,
                    budget_bytes: 5600 * MIB,
                    local_used_bytes: 800 * MIB,
                    global_used_bytes: global_mib * MIB,
                },
            )
            .unwrap();
    }

    fn advance(&mut self, transfer: u64, graphics: u64) -> Vec<Retired> {
        self.coordinator
            .advance(
                self.now,
                Timelines { transfer, graphics },
                &mut self.backend,
            )
            .unwrap()
    }
}

#[test]
fn zero_one_two_batches_and_nonblocking_backpressure() {
    let mut lab = Lab::new(true);
    assert!(lab.advance(0, 0).is_empty());
    assert_eq!(lab.coordinator.in_flight(), 0);

    assert!(lab.coordinator.enqueue(vec![Priority::P1, Priority::P0]));
    assert!(lab.advance(0, 0).is_empty());
    assert_eq!(lab.coordinator.in_flight(), 1);
    let (timeline, acquire, uploads) = &lab.backend.batches[0];
    assert_eq!(
        *timeline,
        Timelines {
            transfer: 1,
            graphics: 1
        }
    );
    assert_eq!(
        *acquire,
        Some(PendingAcquire {
            from: 1,
            to: 0,
            wait_transfer: 1
        })
    );
    assert_eq!(
        uploads
            .iter()
            .map(|upload| upload.priority)
            .collect::<Vec<_>>(),
        [Priority::P0, Priority::P1]
    );
    assert_eq!(uploads[0].parent, uploads[1].parent);
    assert_eq!(uploads[0].parent_bytes, 16 * MIB);
    assert_eq!(uploads[1].offset - uploads[0].offset, MIB);

    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    assert!(!lab.coordinator.enqueue(vec![Priority::P0]));
    assert!(lab.advance(0, 0).is_empty());
    assert_eq!(lab.coordinator.in_flight(), 2);
    assert_eq!(lab.coordinator.queued(), 1);
    assert_eq!(lab.backend.batches.len(), 2);
    assert!(lab.advance(1, 0).is_empty());
    assert_eq!(lab.backend.batches.len(), 2);
    assert_eq!(lab.advance(1, 1).len(), 1);
    assert_eq!(lab.backend.batches.len(), 3);
    assert_eq!(lab.advance(3, 3).len(), 2);
    assert_eq!(lab.coordinator.in_flight(), 0);
    lab.coordinator.close(&mut lab.backend).unwrap();
    assert!(!lab.backend.releases.is_empty());
}

#[test]
fn elevated_cancels_p2_before_and_after_dispatch() {
    let mut lab = Lab::new(false);
    assert_eq!(
        lab.coordinator.decision(lab.now).unwrap().pressure,
        Pressure::Normal
    );
    assert!(lab.coordinator.enqueue(vec![Priority::P2, Priority::P0]));
    lab.advance(0, 0);
    let (_, acquire, items) = &lab.backend.batches[0];
    assert_eq!(*acquire, None);
    assert_eq!(items[1].priority, Priority::P2);
    assert_eq!(items[1].parent_bytes, 4 * MIB);
    assert_ne!(items[1].parent, items[0].parent);

    assert!(lab.coordinator.enqueue(vec![Priority::P2]));
    assert!(lab.coordinator.enqueue(vec![Priority::P2, Priority::P1]));
    lab.budget(4100);
    assert_eq!(
        lab.coordinator.decision(lab.now).unwrap().pressure,
        Pressure::Elevated
    );
    assert_eq!(
        lab.advance(1, 1),
        [Retired {
            batch: 1,
            cancelled_p2: true
        }]
    );
    assert_eq!(lab.coordinator.queued(), 0);
    assert_eq!(lab.backend.batches.len(), 2);
    assert_eq!(lab.backend.batches[1].2.len(), 1);
    assert_eq!(lab.backend.batches[1].2[0].priority, Priority::P1);
}

#[test]
fn stale_telemetry_closes_admission_while_both_flights_drain() {
    let mut lab = Lab::new(true);
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    lab.advance(0, 0);
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    lab.now += VRAM_TTL + Duration::from_millis(1);
    assert!(lab.advance(2, 0).is_empty());
    assert_eq!(lab.coordinator.in_flight(), 2);
    assert_eq!(lab.advance(2, 1).len(), 1);
    assert_eq!(lab.advance(2, 2).len(), 1);
    assert_eq!(lab.backend.batches.len(), 2);
    assert_eq!(lab.coordinator.queued(), 1);
    lab.budget(1000);
    lab.advance(2, 2);
    assert_eq!(lab.backend.batches.len(), 3);
    lab.now = lab.epoch + AC_TTL + Duration::from_millis(1);
    lab.budget(1000);
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    assert_eq!(lab.advance(3, 3).len(), 1);
    assert_eq!(lab.backend.batches.len(), 3);
}

#[test]
fn quarantine_and_transfer_do_not_block_other_slabs() {
    let mut ring = SlabbedStagingRing::default();
    let first = ring.try_hold(1).unwrap();
    let second = ring.try_hold(1).unwrap();
    ring.submitted(&first, 1);
    ring.submitted(&second, 2);
    assert!(ring.quarantine(first[0]));
    let remaining = ring.try_hold(6).unwrap();
    assert!(ring.try_hold(1).is_none());
    ring.complete(2);
    assert_eq!(ring.try_hold(1), Some(second));
    assert!(ring.try_hold(1).is_none());
    ring.rollback(&remaining);
    assert_eq!(ring.try_hold(6), Some(remaining));
}

#[test]
fn failed_frame_admission_rolls_back_earlier_slabs_and_reservations() {
    let mut lab = Lab::new(false);
    for slab in 1..SLAB_COUNT {
        assert!(lab.coordinator.quarantine_slab(slab));
    }
    assert!(lab.coordinator.enqueue(vec![Priority::P0, Priority::P1]));
    assert!(lab.advance(0, 0).is_empty());
    assert!(lab.backend.batches.is_empty());
    assert_eq!(lab.coordinator.retention.stats().payload, 0);
    assert_eq!(lab.coordinator.manager.status().unwrap().pending_bytes, 0);
    assert_eq!(lab.coordinator.staging.try_hold(1), Some(vec![0]));
}

#[test]
fn retirement_requires_both_queue_counters() {
    let mut lab = Lab::new(true);
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    assert!(lab.coordinator.enqueue(vec![Priority::P0]));
    lab.advance(0, 0);
    assert!(lab.advance(0, 1).is_empty());
    assert_eq!(lab.coordinator.retention.stats().payload, 2 * COPY_BYTES);
    assert_eq!(
        lab.advance(2, 1),
        [Retired {
            batch: 1,
            cancelled_p2: false
        }]
    );
    assert_eq!(lab.coordinator.retention.stats().payload, COPY_BYTES);
    assert_eq!(
        lab.advance(2, 2),
        [Retired {
            batch: 2,
            cancelled_p2: false
        }]
    );
    assert_eq!(lab.coordinator.retention.stats().payload, 0);
}

#[test]
fn optimal_targets_share_only_a_compatible_parent_and_fit_with_alignment() {
    let color = ImageRequirements {
        bytes: 8 * MIB,
        alignment: 256,
        memory_type: 1,
    };
    let mut depth = color;
    let placement = Targets::place([color, depth]).unwrap();
    assert_eq!(placement.committed, 16 * MIB);
    assert_eq!(placement.images[1].offset, 8 * MIB);
    depth.memory_type = 2;
    let placement = Targets::place([color, depth]).unwrap();
    assert_eq!(placement.committed, 32 * MIB);
    assert_eq!(placement.images[1].parent, 1);
    depth.memory_type = 1;
    depth.bytes += 256;
    assert_eq!(Targets::place([color, depth]).unwrap().images[1].parent, 1);
}
