use super::*;
use crate::sampling::decode;
use std::{
    fs,
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
};

fn directory() -> std::path::PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::var_os("RETENTION_TEST_ROOT")
        .expect("set isolated RETENTION_TEST_ROOT inside laboratory");
    let f = std::path::PathBuf::from(root).join(format!(
        "{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&f).unwrap();
    f
}
fn open(case: &Path, mode: &str) -> Result<Owner> {
    let log = case.join(format!("logs-{mode}"));
    if !log.exists() {
        fs::create_dir(&log).map_err(err)?;
    }
    let owner = Owner::launch(
        Path::new(&std::env::var_os("RETENTION_TEST_OWNER").expect("synthetic owner binary")),
        &log,
        Launch {
            state: &case.join("state"),
            fixture: Some(mode),
            validate: false,
            diagnostic: false,
            consultation: mode.starts_with("consult_"),
            presend: matches!(mode, "presend" | "presend_real_denied"),
            owner: u64::from(std::process::id()),
            generation: 707,
            ac: "/no-physical-source",
            sample: Duration::from_millis(100),
            command: Duration::from_millis(300),
        },
    )?;
    if !mode.starts_with("consult_") {
        let ready = owner.line("READY")?;
        require(ready[..3] == owner.identity(), "mock identity")?;
    }
    Ok(owner)
}
fn prepare(owner: &mut Owner) -> (Flight, Key) {
    owner.command("PREP", [2, 64, 0, 0, 0], "REQ").unwrap();
    owner.command("ALLOC", [7, 64, 1, 0, 64], "ALLOC").unwrap();
    owner.command("BIND", [2, 7, 0, 64, 0], "BIND").unwrap();
    let key = Key {
        owner: owner.owner,
        generation: owner.generation,
        queue: 0,
        batch: 1,
        fence: 1,
    };
    (Flight::new(owner.channel()), key)
}
fn sample(o: &mut Owner, seq: u64) -> Result<()> {
    let start = Instant::now();
    let words = o.command("SAMPLE", [0; 5], "SAMPLE")?;
    let s = decode(&words, o.generation, seq, start.elapsed())?;
    o.ledger.captured(s.seq, s.live)
}
fn drain(o: &mut Owner, seq: u64) -> Result<()> {
    o.drain(|o| {
        if o.ledger.debt > 0 {
            assert!(o.ledger.captured(0, 0).is_err());
            assert!(o.ledger.captured(seq, 1).is_err());
        }
        sample(o, seq)
    })
}
fn consume(o: &mut Owner, g: &mut Flight, k: Key, verb: &str, s: Stage) -> Result<()> {
    let r = o.evidence(verb, [k.batch, 0, 0, 0, 0], s, k)?;
    g.accept(r).map(|_| ())
}
fn clean(o: &mut Owner) -> Result<()> {
    o.close_session().map(|_| ())
}
fn assert_unknown(case: &Path) {
    assert!(
        open(case, "replacement")
            .err()
            .unwrap()
            .contains("prior session")
    );
    let record = fs::read_to_string(case.join("state/session")).unwrap();
    assert!(!record.starts_with("R2F CLEAN "));
}
fn available(case: &Path) -> bool {
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(case.join("state/owner.lock"))
        .unwrap();
    file.try_lock().is_ok()
}
fn wait_exit(case: &Path, pid: u64) {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        let live = fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit_once(") ")
                .is_some_and(|(_, f)| !f.starts_with("Z ") && !f.starts_with("X "))
        });
        if !live && available(case) {
            return;
        }
        assert!(Instant::now() < until, "fixture owner still running {pid}");
        thread::sleep(Duration::from_millis(10));
    }
}
#[test]
fn a_authorized_denial_drain_reconcile_clean_and_lock_inode_reused() {
    let case = directory();
    let path = case.join("state/owner.lock");
    let mut o = open(&case, "deny").unwrap();
    use std::os::unix::fs::MetadataExt;
    let inode = path.metadata().unwrap().ino();
    let (mut gate, k) = prepare(&mut o);
    let stage = o.dispatch(&mut gate, k, [1, 2, 1, 1, 0]).unwrap();
    assert_eq!(stage, Stage::CancelledUnsubmitted);
    assert_eq!(o.ledger.prepared, 1);
    assert_eq!(o.ledger.sent, 0);
    assert!(gate.idle() && o.ledger.idle());
    assert!(
        gate.accept(Receipt {
            seal: o.seal.clone(),
            key: k,
            stage
        })
        .is_err()
    );
    drain(&mut o, 1).unwrap();
    assert_eq!(o.ledger.debt, 0);
    drop(o);
    let mut second = open(&case, "normal").unwrap();
    assert_eq!(inode, path.metadata().unwrap().ino());
    sample(&mut second, 1).unwrap();
    clean(&mut second).unwrap();
}
#[test]
fn b_prepared_timeout_and_c_forged_or_incomplete_cancellation_keep_charge() {
    for mode in [
        "no_run_reply",
        "forged",
        "wrong_generation",
        "wrong_batch",
        "fence_present",
    ] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        let (mut gate, k) = prepare(&mut o);
        assert!(o.dispatch(&mut gate, k, [1, 2, 1, 1, 0]).is_err());
        assert_eq!(o.ledger.remaining(), (1, 1));
        assert!(!o.usable && !gate.idle() && !o.ledger.idle());
        assert!(drain(&mut o, 1).is_err());
        if mode == "no_run_reply" {
            assert_eq!(wait_child(&mut o.child).code(), Some(23));
        }
        drop(o);
        assert_unknown(&case);
    }
}
#[test]
fn d_after_sent_rejected_and_f_disconnect_before_done_quarantined() {
    for mode in ["after_sent", "disconnect"] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        let (mut gate, k) = prepare(&mut o);
        assert_eq!(
            o.dispatch(&mut gate, k, [1, 2, 1, 1, 0]).unwrap(),
            Stage::Sent
        );
        assert!(consume(&mut o, &mut gate, k, "WAIT", Stage::Done).is_err());
        assert_eq!(o.ledger.remaining(), (1, 1));
        assert!(!gate.idle() && !o.usable);
        drop(o);
        assert_unknown(&case);
    }
}
#[test]
fn e_post_sent_stop_allows_wait_consume_and_g_free_remains_debt_until_fresh_capture() {
    let case = directory();
    let mut o = open(&case, "normal").unwrap();
    let (mut gate, k) = prepare(&mut o);
    sample(&mut o, 1).unwrap();
    assert_eq!(
        o.dispatch(&mut gate, k, [1, 2, 1, 1, 0]).unwrap(),
        Stage::Sent
    );
    o.command("STOP", [0; 5], "STOP").unwrap();
    consume(&mut o, &mut gate, k, "WAIT", Stage::Done).unwrap();
    consume(&mut o, &mut gate, k, "CONSUME", Stage::Consumed).unwrap();
    assert!(gate.idle());
    drain(&mut o, 2).unwrap();
    assert_eq!((o.ledger.remaining(), o.ledger.debt), ((0, 0), 0));
}
#[test]
fn h_partial_cleanup_and_i_clean_exit_without_receipt_do_not_certify() {
    for mode in ["partial", "no_receipt"] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        prepare(&mut o);
        assert!(drain(&mut o, 1).is_err());
        assert!(wait_child(&mut o.child).success());
        assert!(o.finish().is_err());
        drop(o);
        assert_unknown(&case);
    }
}
#[test]
fn j_late_silent_and_alive_after_timeout_keep_exclusion() {
    for mode in ["late", "silent"] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        let pid = o.pid();
        assert!(sample(&mut o, 1).is_err());
        let start = process_start(pid).unwrap();
        assert!(!crate::session::same_process(
            [pid, start],
            [pid, start + 1]
        ));
        assert!(!available(&case));
        if mode == "silent" {
            drop(o);
            assert!(
                open(&case, "second-while-live")
                    .err()
                    .unwrap()
                    .contains("lock held")
            );
            wait_exit(&case, pid);
        } else {
            assert!(o.child.try_wait().unwrap().is_none());
            drop(o);
            wait_exit(&case, pid);
        }
        assert_unknown(&case);
    }
}
#[test]
fn two_coordinators_and_corrupt_or_incomplete_persistent_records() {
    let case = directory();
    let barrier = Barrier::new(2);
    thread::scope(|threads| {
        for mode in ["normal", "contest"] {
            let case = &case;
            let barrier = &barrier;
            threads.spawn(move || {
                barrier.wait();
                let result = open(case, mode);
                barrier.wait();
                if let Ok(mut o) = result {
                    clean(&mut o).unwrap();
                } else {
                    assert!(result.err().unwrap().contains("lock held"));
                }
            });
        }
    });
    assert!(
        fs::read_to_string(case.join("state/session"))
            .unwrap()
            .contains(" CLEAN ")
    );
    let clean = fs::read_to_string(case.join("state/session")).unwrap();
    let pending = clean.replacen("R2F CLEAN ", "R2F LIVE ", 1);
    fs::write(case.join("state/session"), &pending).unwrap();
    assert_unknown(&case);
    crate::session::recover_verified(&case.join("state")).unwrap();
    assert_eq!(
        fs::read_to_string(case.join("state/session")).unwrap(),
        clean
    );
    for bad in ["corrupt\n", "R2F STARTING interrupted\n"] {
        fs::write(case.join("state/session"), bad).unwrap();
        assert_unknown(&case);
        assert!(crate::session::recover_verified(&case.join("state")).is_err());
        assert_eq!(fs::read_to_string(case.join("state/session")).unwrap(), bad);
    }
}
#[test]
fn abrupt_coordinator_exit_subprocess_entry() {
    let Some(dir) = std::env::var_os("RETENTION_ABRUPT_CASE") else {
        return;
    };
    let case = std::path::PathBuf::from(dir);
    let mut o = open(&case, "silent").unwrap();
    assert!(sample(&mut o, 1).is_err());
    fs::write(case.join("owner.pid"), o.pid().to_string()).unwrap();
    std::process::exit(29);
}
#[test]
fn coordinator_exit_preserves_lock_in_owner_and_journal_blocks_after_exit() {
    let case = directory();
    let mut first = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ipc::process_tests::abrupt_coordinator_exit_subprocess_entry",
            "--nocapture",
        ])
        .env("RETENTION_ABRUPT_CASE", &case)
        .spawn()
        .unwrap();
    let status = wait_child(&mut first);
    assert_eq!(status.code(), Some(29));
    let pid: u64 = fs::read_to_string(case.join("owner.pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        open(&case, "second-while-live")
            .err()
            .unwrap()
            .contains("lock held")
    );
    wait_exit(&case, pid);
    assert_unknown(&case);
    let native = fs::read_to_string(case.join("logs-silent/native.log")).unwrap();
    assert!(native.contains(&format!("MOCK_EXIT {pid} 19")));
}
#[test]
fn artificial_pause_is_checked_before_operation_through_real_ipc() {
    let case = directory();
    let mut o = open(&case, "pause_revalidate").unwrap();
    let (mut gate, k) = prepare(&mut o);
    assert_eq!(
        o.dispatch(&mut gate, k, [1, 2, 1, 1, 0]).unwrap(),
        Stage::CancelledUnsubmitted
    );
    drain(&mut o, 1).unwrap();
    assert!(
        fs::read_to_string(case.join("logs-pause_revalidate/native.log"))
            .unwrap()
            .contains("MOCK_REVALIDATION")
    );
}
fn wait_child(child: &mut Child) -> std::process::ExitStatus {
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("owned test child exceeded its deadline");
}
#[test]
fn competing_coordinator_subprocess_entry() {
    let Some(dir) = std::env::var_os("RETENTION_CONTEST_CASE") else {
        return;
    };
    let case = std::path::PathBuf::from(dir);
    let mut o = open(&case, "normal").unwrap();
    fs::write(case.join("coordinator.ready"), o.pid().to_string()).unwrap();
    let limit = Instant::now() + Duration::from_secs(2);
    while !case.join("coordinator.release").exists() {
        assert!(Instant::now() < limit, "contest coordinator not released");
        thread::sleep(Duration::from_millis(5));
    }
    clean(&mut o).unwrap();
}
#[test]
fn separate_live_coordinators_compete_before_clean_releases_lock() {
    let case = directory();
    let mut first = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ipc::process_tests::competing_coordinator_subprocess_entry",
            "--nocapture",
        ])
        .env("RETENTION_CONTEST_CASE", &case)
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(2);
    while !case.join("coordinator.ready").exists() {
        assert!(
            Instant::now() < limit,
            "contest coordinator startup timeout"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let conflict = open(&case, "contest");
    fs::write(case.join("coordinator.release"), "release").unwrap();
    assert!(wait_child(&mut first).success());
    assert!(conflict.err().unwrap().contains("lock held"));
    clean(&mut open(&case, "replacement").unwrap()).unwrap();
}

#[test]
fn pilot_reason_is_authenticated_and_scoped_to_armed_launch() {
    for mode in ["presend", "presend_real_denied", "unarmed_injected"] {
        let case = directory();
        let mut owner = open(&case, mode).unwrap();
        let (mut gate, k) = prepare(&mut owner);
        let result = owner.dispatch(&mut gate, k, [1, 2, 1, 1, 0]);
        match mode {
            "presend" => {
                assert_eq!(result.unwrap(), Stage::CancelledUnsubmitted);
                assert_eq!(owner.injected_cancel, Some(1));
                assert_eq!(owner.ledger.sent, 0);
                drain(&mut owner, 1).unwrap();
                drop(owner);
                crate::session::inspect(&case.join("state"), true).unwrap();
            }
            "presend_real_denied" => {
                assert_eq!(result.unwrap(), Stage::CancelledUnsubmitted);
                assert_eq!(owner.injected_cancel, None);
                drain(&mut owner, 1).unwrap();
            }
            _ => {
                assert!(result.is_err() && !gate.idle() && !owner.usable);
                assert_eq!(owner.ledger.remaining(), (1, 1));
            }
        }
    }
}

fn consult_real_without_gpu(case: &Path, ac: &Path) -> Result<Owner> {
    Owner::launch(
        Path::new(&std::env::var_os("RETENTION_TEST_REAL_OWNER").expect("owner C binary")),
        case,
        Launch {
            state: &case.join("state"),
            sample: Duration::from_millis(500),
            command: Duration::from_millis(500),
            fixture: Some("file_only"),
            validate: false,
            diagnostic: false,
            consultation: true,
            presend: true,
            owner: u64::from(std::process::id()),
            generation: 707,
            ac: ac.to_str().unwrap(),
        },
    )
}

#[test]
#[ignore = "requires compiling the Vulkan/NVML owner C binary; no physical GPU is needed"]
fn real_consultation_exits_before_vulkan_on_offline_file_and_read_error() {
    for case_type in ["offline", "open_error", "read_error"] {
        let case = directory();
        let ac = case.join("fake-online");
        if case_type == "offline" {
            fs::write(&ac, "0\n").unwrap();
        }
        if case_type == "read_error" {
            fs::create_dir(&ac).unwrap();
        }
        let mut o = consult_real_without_gpu(&case, &ac).unwrap();
        assert!(o.command("ALLOC", [7, 64, 0, 0, 0], "ALLOC").is_err());
        assert!(!o.consult().unwrap());
        assert!(o.accredited);
        let native = fs::read_to_string(case.join("native.log")).unwrap();
        assert!(native.contains("CONSULT_CLOSED") && !native.contains("GPU pci="));
        let marker = match case_type {
            "offline" => "ConfirmedOffline",
            "open_error" => "OpenError",
            _ => "ReadError",
        };
        let ac_log = fs::read_to_string(case.join("ac-reader.log")).unwrap();
        assert!(ac_log.contains(marker));
        drop(o);
        crate::session::inspect(&case.join("state"), false).unwrap();
        assert!(crate::session::inspect(&case.join("state"), true).is_err());
    }
}

#[test]
fn blocked_consultation_preserves_live_exclusion_and_uncertainty() {
    let case = directory();
    let mut o = open(&case, "consult_blocked").unwrap();
    let pid = o.pid();
    assert!(o.consult().is_err());
    assert!(!o.usable && !o.can_close_administrative());
    drop(o);
    assert!(open(&case, "second").err().unwrap().contains("lock held"));
    wait_exit(&case, pid);
    assert_unknown(&case);
}

#[test]
fn simulated_errno_and_administrative_closures_require_complete_private_evidence() {
    let case = directory();
    let mut o = open(&case, "consult_error").unwrap();
    assert!(!o.consult().unwrap());
    assert!(o.accredited);
    drop(o);
    for mode in ["consult_admin", "consult_partial", "consult_forged"] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        assert!(o.consult().unwrap());
        o.line("READY").unwrap();
        assert!(o.command("PREP", [2, 64, 0, 0, 0], "REQ").is_err());
        let result = o.close_administrative("synthetic failed full capture");
        if mode == "consult_admin" {
            assert!(result.is_ok() && o.accredited);
            drop(o);
            crate::session::inspect(&case.join("state"), false).unwrap();
        } else {
            assert!(result.is_err() && !o.accredited);
            drop(o);
            assert_unknown(&case);
        }
    }
}

#[test]
fn administrative_close_forbidden_after_open_attempt_with_or_without_reply() {
    for mode in ["consult_open", "consult_timeout_open"] {
        let case = directory();
        let mut o = open(&case, mode).unwrap();
        assert!(o.consult().unwrap());
        o.line("READY").unwrap();
        let result = o.command("OPEN_DEVICE", [0; 5], "OPEN_DEVICE");
        assert_eq!(result.is_ok(), mode == "consult_open");
        assert!(o.device_requested && !o.can_close_administrative());
        assert!(o.close_administrative("must reject").is_err());
        if mode == "consult_timeout_open" {
            assert_eq!(wait_child(&mut o.child).code(), Some(23));
        }
        drop(o);
        assert_unknown(&case);
    }
}
