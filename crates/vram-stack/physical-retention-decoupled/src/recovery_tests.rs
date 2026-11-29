use super::*;
use std::{
    fs::{DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

const INCIDENT: &[&str] = &[
    "build.log",
    "preflight.log",
    "offline.sha256",
    "coordinator.log",
    "pilot/native.log",
    "bin/coordinator",
    "bin/owner",
    "exit.log",
    "session-final-inspection.log",
    "session-record.txt",
];
const PRODUCERS: &[&str] = &["owner.c", "src/main.rs", "src/sampling.rs", "src/ipc.rs"];
struct Fixture {
    root: PathBuf,
    state: PathBuf,
    names: Vec<String>,
}
impl Fixture {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let root = PathBuf::from(std::env::var_os("RETENTION_TEST_ROOT").unwrap()).join(format!(
            "recovery-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let lab = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let names: Vec<_> = INCIDENT
            .iter()
            .map(|n| format!("{ARCHIVE}/{n}"))
            .chain(PRODUCERS.iter().map(|n| format!("{SOURCE}/{n}")))
            .collect();
        for name in &names {
            let dest = root.join(name);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(lab.join(name), dest).unwrap();
        }
        let state = root.join("shared-state");
        DirBuilder::new().mode(0o700).create(&state).unwrap();
        let lock = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(state.join("owner.lock"))
            .unwrap();
        let m = lock.metadata().unwrap();
        let fixture = Self { root, state, names };
        let original = fs::read_to_string(fixture.incident("session-record.txt")).unwrap();
        publish(&fixture.state, "session", original.trim_end()).unwrap();
        fixture.mutate("pilot/native.log", |s| {
            s.replace(
                "LOCK_DOMAIN 53 4771787",
                &format!("LOCK_DOMAIN {} {}", m.dev(), m.ino()),
            )
        });
        fixture.mutate("session-final-inspection.log", |s| {
            s.replace(
                "dev=53 inode=4771787",
                &format!("dev={} inode={}", m.dev(), m.ino()),
            )
        });
        fixture
    }
    fn incident(&self, n: &str) -> PathBuf {
        self.root.join(ARCHIVE).join(n)
    }
    fn mutate(&self, n: &str, f: impl FnOnce(String) -> String) {
        let p = self.incident(n);
        fs::write(&p, f(fs::read_to_string(&p).unwrap())).unwrap();
    }
    fn seal(&self) -> String {
        let mut m = String::new();
        for name in &self.names {
            let b = fs::read(self.root.join(name)).unwrap();
            m.push_str(&format!("{}  {name}\n", hash(&b).unwrap()));
        }
        fs::write(self.incident("SHA256SUMS"), &m).unwrap();
        hash(m.as_bytes()).unwrap()
    }
    fn do_it(&self, apply: bool, pin: &str, probe: ProcessProbe<'_>) -> Result<String> {
        execute(&self.root, &self.state, apply, pin, self.names.len(), probe)
    }
    fn unchanged(&self) {
        assert_eq!(
            fs::read(self.state.join("session")).unwrap(),
            fs::read(self.incident("session-record.txt")).unwrap()
        );
    }
}
fn gone(_: &str, _: u64, _: u64) -> Result<bool> {
    Ok(true)
}

#[test]
#[ignore = "requires archived incident evidence not present in this checkout; do not synthesize it"]
fn inspect_and_apply_publish_distinct_terminal_without_destroying_original() {
    let f = Fixture::new();
    let pin = f.seal();
    let before = f.do_it(false, &pin, &gone).unwrap();
    assert!(before.contains("admin_cleanup=UNATTESTED"));
    assert!(before.contains("reason=CONFIRMED_OFFLINE_BEFORE_OPEN_DEVICE"));
    assert!(!f.state.join(PROOF).exists());
    assert_eq!(f.do_it(true, &pin, &gone).unwrap(), before);
    assert_eq!(
        fs::read_to_string(f.state.join(PROOF)).unwrap(),
        format!("{before}\n")
    );
    f.unchanged();
    assert!(!f.state.join("cleanup-proof").exists());
    assert!(f.do_it(true, &pin, &gone).is_err());
    let lock = lock_existing(&f.state, true).unwrap();
    assert!(accept_overlay(&f.root, &f.state, &lock, &pin, f.names.len(), &gone).unwrap());
    publish(&f.state, PROOF, "fabricated replacement").unwrap();
    assert!(accept_overlay(&f.root, &f.state, &lock, &pin, f.names.len(), &gone).is_err());
}

#[test]
#[ignore = "requires archived incident evidence not present in this checkout; do not synthesize it"]
fn after_open_unknown_open_zero_with_missing_evidence_wrong_generation_token_and_fake_receipt() {
    for (name, addition) in [
        (
            "pilot/native.log",
            "SERVICE_BEGIN OPEN_DEVICE 0 888\nSERVICE_END OPEN_DEVICE 0 888 900\n",
        ),
        (
            "coordinator.log",
            "20 IPC OPEN_DEVICE 0 3000000000 3000000020 Err(\"timed out\")\n",
        ),
        ("pilot/native.log", "ADMIN_CLEAN 12\n"),
    ] {
        let f = Fixture::new();
        f.mutate(name, |mut s| {
            s.push_str(addition);
            s
        });
        assert!(f.do_it(false, &f.seal(), &gone).is_err());
    }
    for (old, new) in [
        ("6070162708413921798", "6070162708413921799"),
        (
            "974d4b13c5ad6ac029161b7255e00b19",
            "00000000000000000000000000000000",
        ),
        ("SERVICE_END SAMPLE", "SERVICE_END OMISSION"),
    ] {
        let f = Fixture::new();
        f.mutate("pilot/native.log", |s| s.replacen(old, new, 1));
        assert!(f.do_it(false, &f.seal(), &gone).is_err());
    }
    let f = Fixture::new();
    publish(&f.state, PROOF, "fabricated R2R ABORTED_NO_EXPOSURE").unwrap();
    assert!(f.do_it(true, &f.seal(), &gone).is_err());
}

#[test]
#[ignore = "requires archived incident evidence not present in this checkout; do not synthesize it"]
fn altered_manifest_truncated_archive_changed_journal_and_wrong_inode() {
    let f = Fixture::new();
    let pin = f.seal();
    f.mutate("SHA256SUMS", |s| {
        s.replace("coordinator.log", "coordinator.forged")
    });
    assert!(f.do_it(false, &pin, &gone).is_err());
    let f = Fixture::new();
    let pin = f.seal();
    f.mutate("pilot/native.log", |s| s[..s.len() / 2].to_owned());
    assert!(f.do_it(false, &pin, &gone).is_err());
    let f = Fixture::new();
    let pin = f.seal();
    publish(&f.state, "session", "R2F QUARANTINED:0:0:0 changed").unwrap();
    assert!(f.do_it(true, &pin, &gone).is_err());
    let f = Fixture::new();
    let pin = f.seal();
    fs::rename(f.state.join("owner.lock"), f.state.join("old")).unwrap();
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(f.state.join("owner.lock"))
        .unwrap();
    assert!(f.do_it(false, &pin, &gone).is_err());
}

#[test]
#[ignore = "requires archived incident evidence not present in this checkout; do not synthesize it"]
fn live_owner_rejected_but_pid_reuse_is_not_same_identity() {
    let f = Fixture::new();
    let pin = f.seal();
    let pid = 29464;
    assert!(f.do_it(true, &pin, &|_, p, _| Ok(p != pid)).is_err());
    assert!(!f.state.join(PROOF).exists());
    let result = f.do_it(false, &pin, &|_, p, start| {
        let live_start = if p == pid { start + 1 } else { 0 };
        Ok(!crate::session::same_process([p, start], [p, live_start]))
    });
    assert!(result.is_ok());
}

#[test]
#[ignore = "requires archived incident evidence not present in this checkout; do not synthesize it"]
fn competing_recoveries_are_exclusive_and_interrupted_publication_has_no_credit() {
    let f = Fixture::new();
    let pin = f.seal();
    let stage = f.state.join("session.new");
    fs::create_dir(&stage).unwrap(); // Inject a publish failure before rename.
    assert!(f.do_it(true, &pin, &gone).is_err());
    f.unchanged();
    assert!(!f.state.join(PROOF).exists());
    fs::remove_dir(&stage).unwrap();
    fs::write(&stage, "partial bytes before rename").unwrap();
    assert!(f.do_it(false, &pin, &gone).is_ok());
    assert_eq!(
        fs::read_to_string(&stage).unwrap(),
        "partial bytes before rename"
    );
    let gate = Barrier::new(2);
    let results = thread::scope(|scope| {
        let tasks: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    gate.wait();
                    f.do_it(true, &pin, &gone)
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(f.state.join(PROOF).is_file());
    f.unchanged();
}
