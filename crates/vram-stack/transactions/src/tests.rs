use super::*;
use std::thread;
use std::time::Duration;

#[derive(Default)]
struct Fake {
    live: BTreeMap<u64, u64>,
    fail: Option<Op>,
    after: bool,
    deny: bool,
    no_receipt: bool,
    low: bool,
    cleanup_count: u64,
    inflight: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}
impl Backend for Fake {
    fn exchange(&mut self, c: Command) -> Result<Reply> {
        let fail = self.fail == Some(c.op);
        if fail && !self.after {
            return Err("simulated lost command or failed release".into());
        }
        let mut denied = false;
        let value = match c.op {
            Op::Prep => BLOCK,
            Op::Sample => 0,
            Op::Alloc if self.deny => {
                denied = true;
                0
            }
            Op::Alloc => {
                ensure(
                    c.ticket > 0 && c.bytes == BLOCK && c.charge >= BLOCK,
                    "unauthorized",
                )?;
                ensure(
                    self.live.insert(c.rid, c.bytes).is_none(),
                    "duplicate allocation",
                )?;
                if let Some((ready, resume)) = &self.inflight {
                    ready.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                c.bytes
            }
            Op::Free => self.live.remove(&c.rid).ok_or("unknown physical ID")?,
        };
        if fail {
            return Err("simulated lost reply".into());
        }
        Ok(Reply {
            denied,
            value,
            live: self.live.values().sum(),
            words: 0,
            budget: if self.low { 520 * MIB } else { 5739 * MIB },
            local: 0,
            global: 49 * MIB,
            temp: 49,
            ac: 1,
            service_ns: 0,
        })
    }
    fn shutdown(&mut self) -> Result<()> {
        ensure(!self.no_receipt, "missing teardown receipt")?;
        self.cleanup_count += 1;
        self.live.clear();
        Ok(())
    }
}
fn setup() -> Coordinator<Fake> {
    let mut c = Coordinator::new(Fake::default(), 2).unwrap();
    let size = c.prepare(1).unwrap();
    c.desk.admit(1, size).unwrap();
    c
}
fn check(c: &Coordinator<Fake>, pending: u64, confirmed: u64, live: u64) {
    let (p, k, _, _) = c.desk.counts().unwrap();
    assert_eq!((p, k), (pending, confirmed));
    assert_eq!(c.backend.live.values().sum::<u64>(), live);
    assert!(live <= p + k);
}
fn cleanup(c: &mut Coordinator<Fake>) {
    c.close().unwrap();
    check(c, 0, 0, 0);
    assert_eq!(c.backend.cleanup_count, 1);
}

#[test]
fn normal_duplicate_confirm_and_double_release() {
    let mut c = setup();
    check(&c, BLOCK, 0, 0);
    c.allocate(1).unwrap();
    check(&c, 0, BLOCK, BLOCK);
    assert!(c.desk.transition(1, Phase::Confirmed).is_err());
    check(&c, 0, BLOCK, BLOCK);
    c.release(1).unwrap();
    check(&c, 0, 0, 0);
    assert!(c.release(1).is_err());
    cleanup(&mut c);
}
#[test]
fn definitive_allocation_failure_cancels() {
    let mut c = setup();
    c.backend.deny = true;
    assert!(c.allocate(1).is_err());
    check(&c, 0, 0, 0);
    cleanup(&mut c);
}
#[test]
fn failure_between_allocation_and_confirmation_holds_charge() {
    let mut c = setup();
    assert!(
        c.allocate_with(1, |_, _| Err("injected confirmation failure".to_owned()))
            .is_err()
    );
    check(&c, BLOCK, 0, BLOCK);
    assert!(c.desk.admit(2, BLOCK).is_err());
    cleanup(&mut c);
}
#[test]
fn uncertain_allocation_and_release_keep_the_entire_charge() {
    for op in [Op::Alloc, Op::Free] {
        for after in [false, true] {
            let mut c = setup();
            if op == Op::Free {
                c.allocate(1).unwrap();
            }
            c.backend.fail = Some(op);
            c.backend.after = after;
            let result = if op == Op::Free {
                c.release(1)
            } else {
                c.allocate(1)
            };
            assert!(result.is_err());
            assert!(c.desk.admit(2, BLOCK).is_err());
            let live = if (op == Op::Alloc) == after { BLOCK } else { 0 };
            if op == Op::Alloc {
                check(&c, BLOCK, 0, live);
            } else {
                check(&c, 0, BLOCK, live);
            }
            c.backend.no_receipt = true;
            assert!(c.close().is_err());
            assert_eq!(
                c.desk.counts().unwrap().0 + c.desk.counts().unwrap().1,
                BLOCK
            );
            c.backend.no_receipt = false;
            cleanup(&mut c);
        }
    }
}
#[test]
fn budget_cut_after_reservation_and_before_commit() {
    let mut c = setup();
    c.backend.low = true;
    assert!(c.allocate(1).is_err());
    check(&c, BLOCK, 0, 0);
    cleanup(&mut c);
}
#[test]
fn stale_snapshot_rejects_new_admissions() {
    let mut c = Coordinator::new(Fake::default(), 1).unwrap();
    c.prepare(1).unwrap();
    thread::sleep(Duration::from_millis(510));
    assert_eq!(c.desk.admit(1, BLOCK).unwrap_err(), "Expired");
    check(&c, 0, 0, 0);
    cleanup(&mut c);
}
#[test]
fn worker_failure_after_admission_cannot_cancel_an_inflight_reservation() {
    let mut c = Coordinator::new(Fake::default(), 1).unwrap();
    let size = c.prepare(1).unwrap();
    let desk = c.desk.clone();
    let worker = thread::spawn(move || {
        desk.admit(1, size).unwrap();
        panic!("injected worker failure");
    });
    assert!(worker.join().is_err());
    check(&c, BLOCK, 0, 0);
    c.allocate(1).unwrap();
    check(&c, 0, BLOCK, BLOCK);
    cleanup(&mut c);
}

#[test]
fn worker_dies_while_owner_has_memory_and_has_not_acknowledged() {
    let mut c = setup();
    let desk = c.desk.clone();
    let (ready, wait) = std::sync::mpsc::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    c.backend.inflight = Some((ready, blocked));
    thread::scope(|scope| {
        let actor = scope.spawn(|| c.allocate(1));
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        let observer = desk.clone();
        let failed = scope.spawn(move || {
            drop(observer);
            panic!("simulated disconnected worker");
        });
        assert!(failed.join().is_err());
        assert_eq!(desk.counts().unwrap(), (BLOCK, 0, 1, 0));
        resume.send(()).unwrap();
        actor.join().unwrap().unwrap();
    });
    check(&c, 0, BLOCK, BLOCK);
    cleanup(&mut c);
}

#[test]
fn workers_cannot_substitute_an_unprepared_resource_or_requirement() {
    let mut c = Coordinator::new(Fake::default(), 2).unwrap();
    c.prepare(1).unwrap();
    assert!(c.desk.admit(2, BLOCK).is_err());
    assert!(c.desk.admit(1, BLOCK + 1).is_err());
    check(&c, 0, 0, 0);
    c.desk.admit(1, BLOCK).unwrap();
    check(&c, BLOCK, 0, 0);
    cleanup(&mut c);
}
