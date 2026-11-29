use physical_pools::{Result, err, require};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const O_NOFOLLOW: i32 = 0x20000;
const LIMIT: u64 = 2048;

pub struct Session {
    dir: PathBuf,
    lock: File,
    stamp: String,
    pub token: String,
    child: Option<(u64, u64)>,
}

fn private(m: &fs::Metadata, mode: u32) -> Result<()> {
    let uid = fs::metadata("/proc/self").map_err(err)?.uid();
    require(
        m.uid() == uid && m.mode() & 0o7777 == mode,
        "session path must be privately owned",
    )
}

pub fn process_start(pid: u64) -> Result<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).map_err(err)?;
    s.rsplit_once(") ")
        .and_then(|(_, rest)| rest.split_ascii_whitespace().nth(19))
        .ok_or("missing process start time")?
        .parse()
        .map_err(err)
}
pub fn same_process(recorded: [u64; 2], observed: [u64; 2]) -> bool {
    recorded == observed
}
fn digits(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn boot_id(s: &str) -> bool {
    let sizes = [8, 4, 4, 4, 12];
    s.split('-').count() == 5 && s.split('-').zip(sizes).all(|(p, n)| digits(p, n))
}

fn is_clean(s: &str) -> bool {
    let f: Vec<_> = s.split_ascii_whitespace().collect();
    f.len() == 11
        && f[0] == "R2F"
        && f[1] == "CLEAN"
        && boot_id(f[2])
        && digits(f[3], 32)
        && f[4..10]
            .iter()
            .all(|p| p.parse::<u64>().is_ok_and(|n| n > 0))
        && f[7] == f[4]
        && f[10] == "0"
}

fn lock_session(dir: &Path) -> Result<File> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => fs::File::open(dir.parent().ok_or("missing parent")?)
            .and_then(|f| f.sync_all())
            .map_err(err)?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err(e)),
    }
    let dm = fs::symlink_metadata(dir).map_err(err)?;
    require(dm.is_dir(), "invalid session directory")?;
    private(&dm, 0o700)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(O_NOFOLLOW)
        .mode(0o600)
        .open(dir.join("owner.lock"))
        .map_err(err)?;
    let lm = lock.metadata().map_err(err)?;
    require(lm.is_file() && lm.nlink() == 1, "invalid lock inode")?;
    private(&lm, 0o600)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err("session lock held by live coordinator or owner".into());
        }
        Err(TryLockError::Error(e)) => return Err(err(e)),
    }
    Ok(lock)
}

pub(crate) fn current_boot() -> Result<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(err)?;
    require(boot_id(raw.trim()), "invalid boot identity")?;
    Ok(raw.trim().to_owned())
}

pub(crate) fn read_record(dir: &Path, name: &str) -> Result<Option<String>> {
    let at = dir.join(name);
    match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(&at)
    {
        Ok(file) => {
            let metadata = file.metadata().map_err(err)?;
            private(&metadata, 0o600)?;
            require(
                metadata.is_file() && metadata.len() <= LIMIT,
                "invalid persistent session record",
            )?;
            let mut record = String::new();
            file.take(LIMIT + 1)
                .read_to_string(&mut record)
                .map_err(err)?;
            require(record.len() as u64 <= LIMIT, "oversize session record")?;
            Ok(Some(record))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            require(
                matches!(at.symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound),
                "invalid missing session journal",
            )?;
            Ok(None)
        }
        Err(e) => Err(err(e)),
    }
}

pub(crate) fn publish(dir: &Path, name: &str, record: &str) -> Result<()> {
    require(
        (record.len() as u64) < LIMIT,
        "persistent record exceeds limit",
    )?;
    // A single staging inode, replaced only under the permanent flock.
    let at = dir.join("session.new");
    match fs::remove_file(&at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(err(e)),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&at)
        .map_err(err)?;
    writeln!(file, "{record}").map_err(err)?;
    file.sync_all().map_err(err)?;
    fs::rename(at, dir.join(name)).map_err(err)?;
    File::open(dir).and_then(|f| f.sync_all()).map_err(err)
}

pub(crate) fn lock_existing(dir: &Path, exclusive: bool) -> Result<File> {
    let dm = fs::symlink_metadata(dir).map_err(err)?;
    require(dm.is_dir(), "invalid session directory")?;
    private(&dm, 0o700)?;
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(dir.join("owner.lock"))
        .map_err(err)?;
    let m = lock.metadata().map_err(err)?;
    require(m.is_file() && m.nlink() == 1, "invalid lock inode")?;
    private(&m, 0o600)?;
    if exclusive {
        lock.try_lock().map_err(err)?;
    } else {
        lock.try_lock_shared().map_err(err)?;
    }
    require(
        lock.metadata().map_err(err)?.nlink() == 1,
        "lock inode unlinked",
    )?;
    Ok(lock)
}

fn valid_advisory(dir: &Path, record: &str) -> Result<bool> {
    if !record.starts_with("R2R ") {
        return Ok(false);
    }
    let f: Vec<_> = record.split_ascii_whitespace().collect();
    require(
        f.len() == 13
            && matches!(
                (f[1], f[11]),
                ("CONSULTATIVE_CLOSED", "0") | ("ABORTED_NO_EXPOSURE", "12")
            )
            && crate::recovery::valid_hash(f[12]),
        "bad advisory journal",
    )?;
    require(
        is_clean(&format!("R2F CLEAN {}", f[2..11].join(" "))),
        "bad advisory journal identity",
    )?;
    let proof = read_record(dir, "advisory-proof")?.ok_or("missing advisory receipt")?;
    require(
        crate::recovery::hash(proof.as_bytes())? == f[12],
        "advisory receipt hash mismatch",
    )?;
    let tag = if f[11] == "0" {
        "CONSULT_CLOSED"
    } else {
        "ADMIN_CLOSED"
    };
    let expected = format!("{tag} {} {} {} {} {}", f[4], f[6], f[8], f[3], f[11]);
    require(
        proof.lines().last() == Some(expected.as_str())
            && proof.lines().rev().nth(1) == Some("owner_exit=0"),
        "advisory receipt identity mismatch",
    )?;
    Ok(true)
}

pub fn inspect(dir: &Path, require_clean: bool) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !require_clean => {
            println!("SESSION_STATE NEVER_CREATED {}", dir.display());
            return Ok(());
        }
        Ok(m) => {
            require(m.is_dir(), "invalid session directory")?;
            private(&m, 0o700)?;
        }
        Err(e) => return Err(err(e)),
    }
    let lock = lock_existing(dir, true)?;
    let m = lock.metadata().map_err(err)?;
    let record = read_record(dir, "session")?.ok_or("missing session record")?;
    if !require_clean
        && (valid_advisory(dir, &record)?
            || (record.starts_with("R2F QUARANTINED:0:0:0 ")
                && crate::recovery::adopted(dir, &lock)?))
    {
        println!(
            "SESSION_TERMINAL_NO_EXPOSURE {}\nLOCK_AVAILABLE {} {}",
            record.trim_end(),
            m.dev(),
            m.ino()
        );
        return Ok(());
    }
    let proof = read_record(dir, "cleanup-proof")?.ok_or("missing cleanup proof")?;
    require(
        is_clean(&record) && record == proof,
        "prior session uncertain or cleanup proof mismatch",
    )?;
    println!(
        "SESSION_STATE {}\nLOCK_AVAILABLE {} {}",
        record.trim_end(),
        m.dev(),
        m.ino()
    );
    Ok(())
}

pub fn recover_verified(dir: &Path) -> Result<()> {
    let _lock = lock_session(dir)?;
    let journal = read_record(dir, "session")?.ok_or("missing session record")?;
    let proof = read_record(dir, "cleanup-proof")?.ok_or("missing accredited cleanup proof")?;
    require(
        is_clean(&proof) && journal == proof.replacen("R2F CLEAN ", "R2F LIVE ", 1),
        "no matching cleanup proof for the interrupted close",
    )?;
    let fields: Vec<_> = proof.split_ascii_whitespace().collect();
    if current_boot()? == fields[2] {
        let pid = fields[8].parse().map_err(err)?;
        let start = fields[9].parse().map_err(err)?;
        let path = format!("/proc/{pid}");
        match fs::metadata(path) {
            Ok(_) => require(
                !same_process([pid, start], [pid, process_start(pid)?]),
                "recorded owner still alive",
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(err(e)),
        }
    }
    publish(dir, "session", proof.trim_end())?;
    println!("VERIFIED_JOURNAL_RECOVERY {}", proof.trim_end());
    Ok(())
}

impl Session {
    pub fn root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("component inside laboratory")
            .join(".physical-retention-hardened-state")
    }
    pub fn acquire(dir: &Path, owner: u64, generation: u64) -> Result<Self> {
        let lock = lock_session(dir)?;
        if let Some(reader) = read_record(dir, "ac-reader")? {
            require(
                reader.starts_with("R4 EXITED "),
                "uncertain AC reader from prior session",
            )?;
        }
        if let Some(record) = read_record(dir, "session")? {
            require(
                is_clean(&record)
                    || valid_advisory(dir, &record)?
                    || (record.starts_with("R2F QUARANTINED:0:0:0 ")
                        && crate::recovery::adopted(dir, &lock)?),
                "prior session unresolved or journal corrupt; verified reconciliation required",
            )?;
        } else {
            require(
                read_record(dir, "cleanup-proof")?.is_none()
                    && read_record(dir, "advisory-proof")?.is_none()
                    && read_record(dir, "recovery-proof")?.is_none(),
                "missing journal with existing proof",
            )?;
        }
        let boot = current_boot()?;
        let mut seed = [0; 16];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut seed))
            .map_err(err)?;
        let token = format!("{:032x}", u128::from_ne_bytes(seed));
        let stamp = format!(
            "{} {token} {owner} {} {generation} {owner}",
            boot.trim(),
            process_start(owner)?
        );
        let s = Self {
            dir: dir.to_owned(),
            lock,
            stamp,
            token,
            child: None,
        };
        s.persist("STARTING")?;
        Ok(s)
    }
    pub fn boot(&self) -> &str {
        self.stamp
            .split_ascii_whitespace()
            .next()
            .expect("verified boot")
    }
    pub fn unclean(&self, buffers: usize, allocations: usize, debt: u64) -> Result<()> {
        self.persist(&format!("QUARANTINED:{buffers}:{allocations}:{debt}"))
    }
    pub fn lock_copy(&self) -> Result<File> {
        self.lock.try_clone().map_err(err)
    }
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join("owner.lock")
    }
    pub fn reader_slot_available(&self) -> Result<()> {
        if let Some(old) = read_record(&self.dir, "ac-reader")? {
            require(
                old.starts_with("R4 EXITED ") && !old.contains(&self.token),
                "AC replacement forbidden",
            )?;
        }
        Ok(())
    }
    pub fn record_reader(&self, pid: u64, start: u64) -> Result<()> {
        self.reader_slot_available()?;
        require(
            start > 0 && process_start(pid)? == start,
            "invalid AC reader identity",
        )?;
        if let Some(previous) = read_record(&self.dir, "ac-reader")? {
            require(
                previous.starts_with("R4 EXITED "),
                "cannot replace an unobserved AC reader",
            )?;
        }
        let lock = self.lock.metadata().map_err(err)?;
        let record = format!(
            "R4 LIVE {} {pid} {start} {} {}",
            self.stamp,
            lock.dev(),
            lock.ino()
        );
        publish(&self.dir, "ac-reader", &record)?;
        println!("AC_READER_PUBLISHED {record}");
        Ok(())
    }
    pub fn reader_exited(&self, pid: u64) -> Result<()> {
        let prior = read_record(&self.dir, "ac-reader")?.ok_or("missing AC reader journal")?;
        let fields: Vec<_> = prior.split_ascii_whitespace().collect();
        let prefix = format!("R4 LIVE {} {pid} ", self.stamp);
        require(
            prior.starts_with(&prefix) && fields.len() == 12,
            "unverified AC exit identity",
        )?;
        publish(
            &self.dir,
            "ac-reader",
            &prior.trim_end().replacen("R4 LIVE ", "R4 EXITED ", 1),
        )
    }
    pub fn owner_started(&mut self, pid: u64, start: u64) -> Result<()> {
        require(
            same_process([pid, start], [pid, process_start(pid)?]),
            "owner PID reused",
        )?;
        self.child = Some((pid, start));
        self.persist("LIVE")
    }
    pub fn record_retirement(&self, receipt: &[u64], debt: u64) -> Result<()> {
        let record = format!(
            "R4 PHYSICAL_RETIRED {} owner_exit=0 debt={} reader_exit_not_attested physical_receipt={receipt:?}",
            self.format_record("OBSERVED"),
            debt
        );
        publish(&self.dir, "vulkan-retirement", &record)
    }
    fn require_reader_exit(&self) -> Result<()> {
        if let Some(reader) = read_record(&self.dir, "ac-reader")? {
            require(
                reader.starts_with(&format!("R4 EXITED {} ", self.stamp)),
                "AC exit not attested",
            )?;
        }
        Ok(())
    }
    pub fn finish(&self) -> Result<()> {
        self.require_reader_exit()?;
        require(self.child.is_some(), "unidentified owner")?;
        let record = self.format_record("CLEAN");
        publish(&self.dir, "cleanup-proof", &record)?;
        self.persist("CLEAN")
    }
    pub fn finish_advisory(&self, phase: &str, mask: u64, evidence: &str) -> Result<()> {
        self.require_reader_exit()?;
        require(
            self.child.is_some()
                && matches!(
                    (phase, mask),
                    ("CONSULTATIVE_CLOSED", 0) | ("ABORTED_NO_EXPOSURE", 12)
                ),
            "invalid advisory terminal",
        )?;
        let bytes = format!("{}\n", evidence.trim_end());
        let digest = crate::recovery::hash(bytes.as_bytes())?;
        let record = format!(
            "{} {mask} {digest}",
            self.format_record(phase).replacen("R2F ", "R2R ", 1)
        );
        publish(&self.dir, "advisory-proof", bytes.trim_end())?;
        publish(&self.dir, "session", &record)?;
        println!("SESSION_ADVISORY {record}");
        Ok(())
    }
    fn format_record(&self, phase: &str) -> String {
        let (pid, start) = self.child.unwrap_or_default();
        format!("R2F {phase} {} {pid} {start} 0", self.stamp)
    }
    fn persist(&self, phase: &str) -> Result<()> {
        let record = self.format_record(phase);
        publish(&self.dir, "session", &record)?;
        println!("SESSION_JOURNAL {record}");
        Ok(())
    }
}
