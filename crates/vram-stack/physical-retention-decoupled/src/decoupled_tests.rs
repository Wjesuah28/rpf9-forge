use super::*;
use crate::telemetry::{AC_POWER, TTL_NS};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const TTL_FOR_FAULTS: Duration = Duration::from_nanos(TTL_NS);

fn scratch() -> PathBuf {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let root = PathBuf::from(std::env::var_os("RETENTION_TEST_ROOT").unwrap());
    let path = root.join(format!(
        "decoupled-{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&path).unwrap();
    path
}
fn mock_binary() -> PathBuf {
    PathBuf::from(std::env::var_os("RETENTION_TEST_OWNER").unwrap())
}
fn start(case: &Path, mode: &str, ignore: bool) -> Owner {
    let mut binary = mock_binary();
    if ignore {
        let bin = case.join("bin");
        fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(
            binary.with_file_name("ac-reader-ignore"),
            bin.join("ac-reader"),
        )
        .unwrap();
        std::os::unix::fs::symlink(binary, bin.join("mock-owner")).unwrap();
        binary = bin.join("mock-owner");
    }
    let ac = case.join("online");
    fs::write(&ac, "1\n").unwrap();
    Owner::launch(
        &binary,
        case,
        Launch {
            state: &case.join("state"),
            sample: TTL_FOR_FAULTS,
            command: Duration::from_millis(300),
            fixture: Some(mode),
            diagnostic: false,
            consultation: true,
            presend: false,
            validate: false,
            owner: u64::from(std::process::id()),
            generation: 704,
            ac: ac.to_str().unwrap(),
        },
    )
    .unwrap()
}
fn init(o: &mut Owner) -> (Flight, Key) {
    assert!(o.consult().unwrap());
    o.line("READY").unwrap();
    assert_eq!(o.capture_telemetry().unwrap()[4], 1);
    o.command("OPEN_DEVICE", [0; 5], "OPEN_DEVICE").unwrap();
    o.command("PREP", [2, 64, 0, 0, 0], "REQ").unwrap();
    o.command("ALLOC", [7, 64, 1, 0, 64], "ALLOC").unwrap();
    o.command("BIND", [2, 7, 0, 64, 0], "BIND").unwrap();
    (
        Flight::new(o.channel()),
        Key {
            owner: o.owner,
            generation: o.generation,
            queue: 0,
            batch: 1,
            fence: 1,
        },
    )
}
fn make_fifo(case: &Path) {
    fs::rename(case.join("online"), case.join("ready-old")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(case.join("online"))
            .status()
            .unwrap()
            .success()
    );
}
fn unstick(case: &Path) {
    // The timeout did not cancel the reader's blocked open. Pair its FIFO here.
    assert!(
        Command::new("timeout")
            .args(["2s", "bash", "-c", "printf '1\\n' > \"$1\"", "fifo"])
            .arg(case.join("online"))
            .status()
            .unwrap()
            .success()
    );
}
fn eventually_exit(pid: u64) {
    let until = Instant::now() + Duration::from_secs(3);
    while let Ok(info) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if info.rsplit_once(") ").unwrap().1.starts_with("Z ") {
            break;
        }
        assert!(Instant::now() < until, "test child still alive");
        thread::sleep(Duration::from_millis(10));
    }
}
fn competing_lock(case: &Path) -> bool {
    let lock = fs::File::open(case.join("state/owner.lock")).unwrap();
    lock.try_lock().is_err()
}

#[test]
fn envelopes_check_exact_deadline_identity_aging_and_truncation() {
    let q = Packet::request("11111111111111111111111111111111", 9, 7, AC_POWER, 100);
    let mut r = q.clone();
    r.verb = 'R';
    r.complete = 1;
    r.state = 1;
    r.code = 2;
    r.values[0] = 0x310a;
    r.end = r.begin + TTL_NS;
    assert_eq!(Packet::parse(&r.wire()).unwrap(), r);
    assert!(r.online() && r.same_request(&q, 'R') && r.valid_window(q.begin, r.end));
    assert!(!r.valid_window(q.begin, r.end + 1));
    assert!(!r.valid_window(q.begin, r.end - 1));
    assert!(!r.valid_window(q.begin + 1, r.end));
    for delta in [TTL_NS + 1, 1_002_000_000] {
        r.end = r.begin + delta;
        assert!(!r.valid_window(q.begin, r.end));
    }
    for text in [
        r.wire().trim_end().to_owned(),
        r.wire()[..r.wire().len() - 3].to_owned(),
        "TEL1".into(),
    ] {
        assert!(Packet::parse(&text).is_err());
    }
    let mut later = q.clone();
    later.seq += 1;
    assert!(!r.same_request(&later, 'R')); // duplicate from preceding capture
    later = q.clone();
    later.generation += 1;
    assert!(!r.same_request(&later, 'R'));
    later = q.clone();
    later.token = "22222222222222222222222222222222".into();
    assert!(!r.same_request(&later, 'R'));
    r.end = r.begin - 1;
    assert!(!r.valid_window(q.begin, r.begin));
}

#[test]
fn blocked_reader_keeps_lock_but_control_can_retire_completed_inflight_and_unissued() {
    for stage in ["completed", "inflight", "prepared"] {
        let case = scratch();
        let mut owner = start(&case, "decoupled_normal", stage == "completed");
        let (mut gate, key) = init(&mut owner);
        if stage == "prepared" {
            gate.prepare(key).unwrap();
        } else {
            owner.dispatch(&mut gate, key, [1, 2, 1, 1, 0]).unwrap();
            if stage == "completed" {
                let received = owner
                    .evidence("WAIT", [1, 0, 0, 0, 0], Stage::Done, key)
                    .unwrap();
                gate.accept(received).unwrap();
            }
        }
        make_fifo(&case);
        let reader = owner.ac_reader.as_ref().unwrap().pid();
        assert!(owner.capture_telemetry().is_err());
        let replacement = case.join("replacement.log");
        assert!(
            Ac::launch(
                &mock_binary().with_file_name("ac-reader"),
                &replacement,
                case.join("online").to_str().unwrap(),
                &owner.session,
                owner.generation,
                Duration::from_millis(20)
            )
            .is_err()
        );
        assert!(!replacement.exists());
        assert!(owner.usable && owner.is_frozen());
        if stage == "completed" {
            assert!(
                Command::new("kill")
                    .args(["-TERM", &reader.to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            thread::sleep(Duration::from_millis(20));
            assert!(fs::metadata(format!("/proc/{reader}")).is_ok());
        }
        assert!(owner.capture_telemetry().is_err());
        assert!(owner.command("RUN", [2, 2, 0, 2, 0], "SENT").is_err());
        assert!(owner.retire_after_fault(&mut gate).is_ok());
        assert!(gate.idle() && owner.ledger.idle());
        assert_eq!(owner.ledger.remaining(), (0, 0));
        assert_eq!(owner.ledger.debt, 64);
        let retired = fs::read_to_string(case.join("state/vulkan-retirement")).unwrap();
        assert!(retired.contains("owner_exit=0 debt=64 reader_exit_not_attested"));
        assert!(!owner.accredited);
        assert!(owner.child.try_wait().unwrap().unwrap().success());
        assert!(competing_lock(&case));
        drop(owner);
        assert!(competing_lock(&case));
        let journal = fs::read_to_string(case.join("state/session")).unwrap();
        assert!(journal.starts_with("R2F QUARANTINED:0:0:64 "));
        assert!(!case.join("state/cleanup-proof").exists());
        unstick(&case);
        eventually_exit(reader);
        let log = fs::read_to_string(case.join("ac-reader.log")).unwrap();
        // This never restores the failed session or clears its debt.
        assert_eq!(log.lines().filter(|l| l.starts_with("TEL1 R ")).count(), 3);
        assert!(Session::acquire(&case.join("state"), u64::from(std::process::id()), 8).is_err());
    }
}

#[test]
fn expired_coordinator_ticket_and_partial_receipts_do_not_reconcile() {
    for (mode, expected) in [
        ("decoupled_partial", (0, 1)),
        ("decoupled_no_receipt", (0, 0)),
        ("decoupled_stuck_exit", (0, 0)),
    ] {
        let case = scratch();
        let mut owner = start(&case, mode, false);
        let (mut gate, key) = init(&mut owner);
        thread::sleep(Duration::from_millis(510));
        assert!(owner.dispatch(&mut gate, key, [1, 2, 1, 1, 0]).is_err());
        assert!(owner.fault && owner.usable && owner.ledger.prepared == 0);
        assert!(owner.retire_after_fault(&mut gate).is_err());
        assert_eq!(owner.ledger.remaining(), expected);
        assert!(!owner.accredited);
        assert!(!case.join("state/cleanup-proof").exists());
        let reader = owner.ac_reader.as_ref().unwrap().pid();
        let pid = owner.pid();
        drop(owner);
        eventually_exit(reader);
        eventually_exit(pid);
    }
}

#[test]
fn independent_nvml_and_budget_timeouts_seal_when_control_can_be_blocked() {
    for mode in ["decoupled_timeout_temp", "decoupled_timeout_budget"] {
        let case = scratch();
        let mut owner = start(&case, mode, false);
        assert!(owner.consult().unwrap());
        owner.line("READY").unwrap();
        assert!(owner.capture_telemetry().is_err());
        assert!(owner.fault && !owner.usable);
        assert!(owner.command("OPEN_DEVICE", [0; 5], "OPEN_DEVICE").is_err());
        let mut gate = Flight::new(owner.channel());
        assert!(owner.retire_after_fault(&mut gate).is_err());
        let reader = owner.ac_reader.as_ref().unwrap().pid();
        let pid = owner.pid();
        drop(owner);
        eventually_exit(pid);
        eventually_exit(reader);
    }
}

#[test]
fn budget_and_close_share_owner_command_order() {
    let case = scratch();
    let mut owner = start(&case, "decoupled_slow_budget", false);
    assert!(owner.consult().unwrap());
    owner.line("READY").unwrap();
    let mut ac = owner.ac_reader.as_mut().unwrap().read().unwrap();
    ac.verb = 'E';
    owner.telemetry_exchange(&ac, 'A').unwrap();
    let query = Packet::request(
        &owner.session.token,
        owner.generation,
        ac.seq,
        VULKAN_BUDGET,
        owner.ac_reader.as_ref().unwrap().request_stamp().unwrap(),
    );
    // Queue close on the same byte stream while budget is pending. The
    // serialized backend must reply with the query before the close receipt.
    let commands = format!("{}ADMIN_CLOSE 0 0 0 0 0\n", query.wire());
    owner
        .input
        .as_mut()
        .unwrap()
        .write_all(commands.as_bytes())
        .unwrap();
    let reply = owner
        .replies
        .recv_timeout(Duration::from_millis(250))
        .unwrap();
    assert!(Packet::parse(&reply).unwrap().same_request(&query, 'R'));
    owner
        .advisory_receipt(
            "ADMIN_CLOSED",
            "ABORTED_NO_EXPOSURE",
            12,
            "offline queued close",
            Duration::from_millis(250),
        )
        .unwrap();
    let log = fs::read_to_string(case.join("native.log")).unwrap();
    let begin = log.find("BUDGET_BEGIN").unwrap();
    let end = log.find("BUDGET_END").unwrap();
    let close = log.find("MOCK_COMMAND ADMIN_CLOSE").unwrap();
    assert!(begin < end && end < close);
    assert!(owner.accredited);
    let identity = fs::read_to_string(case.join("state/ac-reader")).unwrap();
    assert!(identity.starts_with("R4 EXITED "));
}

#[test]
fn launched_reader_cannot_read_before_durable_identity() {
    let case = scratch();
    let state = case.join("state");
    let session = Session::acquire(&state, u64::from(std::process::id()), 81).unwrap();
    let (local, remote) = UnixStream::pair().unwrap();
    let mut child = Command::new(mock_binary().with_file_name("ac-reader"))
        .arg("81")
        .arg(case.join("must-not-be-opened"))
        .env("RETENTION_SESSION", &session.token)
        .env("RETENTION_BOOT", session.boot())
        .env("RETENTION_LOCK_PATH", session.lock_path())
        .stdin(Stdio::from(session.lock_copy().unwrap()))
        .stdout(Stdio::from(OwnedFd::from(remote)))
        .stderr(Stdio::from(fs::File::create(case.join("ac.log")).unwrap()))
        .spawn()
        .unwrap();
    local
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut greeting = String::new();
    BufReader::new(&local).read_line(&mut greeting).unwrap();
    assert_eq!(greeting, format!("HELLO {}\n", child.id()));
    drop(session);
    assert!(competing_lock(&case));
    assert!(!state.join("ac-reader").exists());
    assert!(Session::acquire(&state, u64::from(std::process::id()), 82).is_err());
    local.shutdown(std::net::Shutdown::Write).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(exit) = child.try_wait().unwrap() {
            assert!(!exit.success());
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !fs::read_to_string(case.join("ac.log"))
            .unwrap()
            .contains("TEL1")
    );
    assert!(
        fs::read_to_string(state.join("session"))
            .unwrap()
            .starts_with("R2F STARTING ")
    );
}

#[test]
fn abrupt_reader_fixture_entry() {
    let Some(dir) = std::env::var_os("RETENTION_ABRUPT_AC_CASE") else {
        return;
    };
    let case = PathBuf::from(dir);
    let mut owner = start(&case, "decoupled_normal", false);
    assert!(owner.consult().unwrap());
    owner.line("READY").unwrap();
    make_fifo(&case);
    assert!(owner.capture_telemetry().is_err());
    let mut info = fs::File::create(case.join("reader.pid")).unwrap();
    writeln!(info, "{}", owner.ac_reader.as_ref().unwrap().pid()).unwrap();
    std::process::exit(37);
}
#[test]
fn abrupt_coordinator_leaves_reader_exclusion_even_after_control_disappears() {
    let case = scratch();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ipc::decoupled_tests::abrupt_reader_fixture_entry",
            "--nocapture",
        ])
        .env("RETENTION_ABRUPT_AC_CASE", &case)
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(37));
            break;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    let pid: u64 = fs::read_to_string(case.join("reader.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(competing_lock(&case));
    assert!(
        fs::read_to_string(case.join("state/ac-reader"))
            .unwrap()
            .starts_with("R4 LIVE ")
    );
    assert!(Session::acquire(&case.join("state"), u64::from(std::process::id()), 99).is_err());
    unstick(&case);
    eventually_exit(pid);
    assert!(Session::acquire(&case.join("state"), u64::from(std::process::id()), 99).is_err());
}

#[test]
fn reader_closes_inherited_descriptor_even_without_cloexec() {
    let case = scratch();
    let mut session =
        Session::acquire(&case.join("state"), u64::from(std::process::id()), 91).unwrap();
    let pid = u64::from(std::process::id());
    session
        .owner_started(pid, process_start(pid).unwrap())
        .unwrap();
    let acpath = case.join("online");
    fs::write(&acpath, "1\n").unwrap();
    let mut reader = Ac::launch(
        &mock_binary().with_file_name("ac-reader-extra-fd"),
        &case.join("ac.log"),
        acpath.to_str().unwrap(),
        &session,
        91,
        Duration::from_millis(250),
    )
    .unwrap();
    assert!(reader.read().unwrap().online());
    assert!(reader.finish(&session).is_ok());
    assert!(
        fs::read_to_string(case.join("ac.log"))
            .unwrap()
            .contains("AC_DESCRIPTOR_BOUNDARY")
    );
}

#[test]
fn stale_duplicate_and_truncated_ipc_keep_same_pending_request() {
    let case = scratch();
    let mut session =
        Session::acquire(&case.join("state"), u64::from(std::process::id()), 93).unwrap();
    let pid = u64::from(std::process::id());
    session
        .owner_started(pid, process_start(pid).unwrap())
        .unwrap();
    let acpath = case.join("online");
    fs::write(&acpath, "1\n").unwrap();
    let mut reader = Ac::launch(
        &mock_binary().with_file_name("ac-reader-wrong-frames"),
        &case.join("ac.log"),
        acpath.to_str().unwrap(),
        &session,
        93,
        TTL_FOR_FAULTS,
    )
    .unwrap();
    for expected in 0..2 {
        let received = reader.read().unwrap();
        assert_eq!(received.seq, expected);
        assert_eq!(received.generation, 93);
        assert_eq!(received.token, session.token);
        assert!(received.online());
    }
    reader.finish(&session).unwrap();
}
