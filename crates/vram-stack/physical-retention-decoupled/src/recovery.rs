use crate::session::{current_boot, lock_existing, process_start, publish, read_record};
use physical_pools::{Result, err, require};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    process::{Command, Stdio},
};

pub const ARCHIVE: &str = "physical-retention-8.5C.2R.3-P.YwEihvJQ";
const PIN: &str = "b5b5cea7f4f410b169f085ef984261a2bf5882ce4f09446811f95b32fcc14094";
const SOURCE: &str = "physical-retention-presend";
const AC: &str = "/sys/class/power_supply/ADP1/online";
const PROOF: &str = "recovery-proof";
const LIMIT: u64 = 1 << 20;

fn file(path: &Path) -> Result<Vec<u8>> {
    let metadata = path.symlink_metadata().map_err(err)?;
    require(
        metadata.is_file() && metadata.len() <= LIMIT,
        "invalid evidence file",
    )?;
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(err)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(err)?;
    require(
        bytes.len() as u64 <= LIMIT,
        "evidence file grew beyond limit",
    )?;
    Ok(bytes)
}
fn sha_job(data: &[u8], lab: Option<&Path>) -> Result<String> {
    let mut command = Command::new("/usr/bin/sha256sum");
    if let Some(root) = lab {
        command
            .args(["--strict", "--status", "-c", "-"])
            .current_dir(root);
    }
    let mut proc = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(err)?;
    let write = proc
        .stdin
        .take()
        .ok_or("missing digest pipe")?
        .write_all(data);
    let result = proc.wait_with_output().map_err(err)?;
    write.map_err(err)?;
    require(result.status.success(), "SHA-256 verification failed")?;
    String::from_utf8(result.stdout).map_err(err)
}
pub fn hash(data: &[u8]) -> Result<String> {
    let out = sha_job(data, None)?;
    let digest = out
        .split_ascii_whitespace()
        .next()
        .ok_or("missing SHA-256 digest")?;
    require(valid_hash(digest), "unexpected digest shape")?;
    Ok(digest.to_owned())
}
pub fn valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct Archive<'a> {
    root: &'a Path,
    entries: BTreeMap<String, String>,
    digest: &'a str,
}
impl<'a> Archive<'a> {
    fn verify(root: &'a Path, expected: &'a str, count: usize) -> Result<Self> {
        let manifest = file(&root.join(ARCHIVE).join("SHA256SUMS"))?;
        require(hash(&manifest)? == expected, "unapproved incident manifest")?;
        let content = std::str::from_utf8(&manifest).map_err(err)?;
        require(content.ends_with('\n'), "truncated manifest")?;
        let mut entries = BTreeMap::new();
        for line in content.lines() {
            let (digest, path) = line.split_once("  ").ok_or("malformed manifest entry")?;
            let parts = Path::new(path);
            require(
                valid_hash(digest)
                    && parts
                        .components()
                        .all(|c| matches!(c, Component::Normal(_)))
                    && (parts.starts_with(ARCHIVE) || parts.starts_with(SOURCE)),
                "unsafe manifest entry",
            )?;
            require(
                entries.insert(path.to_owned(), digest.to_owned()).is_none(),
                "duplicate manifest entry",
            )?;
        }
        require(entries.len() == count, "unexpected manifest size")?;
        sha_job(&manifest, Some(root))?;
        Ok(Self {
            root,
            entries,
            digest: expected,
        })
    }
    fn digest_for(&self, name: &str) -> Result<&str> {
        self.entries
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| format!("missing sealed evidence {name}"))
    }
    fn read(&self, name: &str) -> Result<String> {
        let data = file(&self.root.join(name))?;
        require(
            hash(&data)? == self.digest_for(name)?,
            "evidence changed after manifest validation",
        )?;
        String::from_utf8(data).map_err(err)
    }
    fn incident(&self, path: &str) -> Result<String> {
        self.read(&format!("{ARCHIVE}/{path}"))
    }
}

#[derive(Debug)]
struct Identity<'a> {
    boot: &'a str,
    token: &'a str,
    coordinator: u64,
    coordinator_start: u64,
    generation: u64,
    owner: u64,
    owner_start: u64,
}
fn number(s: &str) -> Result<u64> {
    s.parse().map_err(err)
}
fn identity(line: &str) -> Result<Identity<'_>> {
    let f: Vec<_> = line.split_ascii_whitespace().collect();
    require(
        f.len() == 11
            && f[0] == "R2F"
            && f[1] == "QUARANTINED:0:0:0"
            && f[4] == f[7]
            && f[10] == "0"
            && f[2].len() == 36
            && f[3].len() == 32
            && f[3].bytes().all(|b| b.is_ascii_hexdigit()),
        "unexpected original journal",
    )?;
    let result = Identity {
        boot: f[2],
        token: f[3],
        coordinator: number(f[4])?,
        coordinator_start: number(f[5])?,
        generation: number(f[6])?,
        owner: number(f[8])?,
        owner_start: number(f[9])?,
    };
    require(
        f[4..10].iter().all(|n| number(n).is_ok_and(|x| x > 0))
            && result.coordinator != result.owner,
        "invalid original identity",
    )?;
    Ok(result)
}
fn one<'a>(text: &'a str, prefix: &str) -> Result<&'a str> {
    let mut found = text.lines().filter(|line| line.starts_with(prefix));
    let item = found
        .next()
        .ok_or_else(|| format!("missing evidence: {prefix}"))?;
    require(found.next().is_none(), "repeated evidence marker")?;
    Ok(item)
}
fn ordered(mut text: &str, markers: &[&str]) -> Result<()> {
    for marker in markers {
        text = text
            .split_once(marker)
            .map(|(_, rest)| rest)
            .ok_or_else(|| format!("missing ordered evidence: {marker}"))?;
    }
    Ok(())
}
fn source_edges(a: &Archive<'_>) -> Result<()> {
    let c = a.read(&format!("{SOURCE}/owner.c"))?;
    ordered(
        &c,
        &["static void fail(const char *why)", "_Exit(EXIT_FAILURE);"],
    )?;
    ordered(
        &c,
        &[
            "static void identify(void)",
            "VK(vkCreateInstance",
            "NV(nvmlInit_v2())",
            "NV(nvmlDeviceGetHandleByPciBusId_v2",
            "GPU pci=",
        ],
    )?;
    require(
        c.matches("setup_queue();").count() == 2,
        "unexpected device setup path",
    )?;
    ordered(
        &c,
        &[
            "presend_pilot=!strcmp(argv[4],\"presend-pilot\");",
            "identify();if(!diagnostic && !presend_pilot)setup_queue();",
            "PRESEND_ARMED",
            "if (!fgets(line,sizeof(line),stdin)) fail(\"owner IPC disconnected\");",
            "if (!strcmp(op,\"SAMPLE\")) sample_now();",
            "else if (presend_pilot && !strcmp(op,\"OPEN_DEVICE\"))",
            "if(exposure(0,0)){setup_queue();puts(\"OPEN_DEVICE 1\");}",
        ],
    )?;
    let rust = a.read(&format!("{SOURCE}/src/main.rs"))?;
    ordered(
        &rust,
        &[
            "fn snapshot(&mut self)",
            "self.sampler.read(&mut self.owner, true)?;",
            "fn presend_pilot(&mut self)",
            "self.snapshot()?;",
            "self.owner.command(\"OPEN_DEVICE\"",
            "self.init(BYTES)?;",
            "self.add(1, BYTES)?;",
            "let result = run.presend_pilot();",
            "run.quarantine();",
            "return result;",
        ],
    )?;
    let sampling = a.read(&format!("{SOURCE}/src/sampling.rs"))?;
    ordered(
        &sampling,
        &[
            "owner.command(\"SAMPLE\"",
            "decode(&raw",
            "SAMPLER_BLOCKED",
            "&& ok == 1",
        ],
    )?;
    let ipc = a.read(&format!("{SOURCE}/src/ipc.rs"))?;
    ordered(
        &ipc,
        &[
            "impl Drop for Owner",
            "Shutdown::Write",
            "self.session.unclean",
            "self.child.try_wait()",
            "REAPED pid=",
        ],
    )?;
    let build = a.incident("build.log")?;
    require(
        build.contains("physical-retention-presend") && build.contains("release"),
        "missing producer build",
    )?;
    let pre = a.incident("preflight.log")?;
    let offline = a.incident("offline.sha256")?;
    for entry in [
        format!("{SOURCE}/owner.c"),
        format!("{SOURCE}/src/main.rs"),
        format!("{SOURCE}/src/sampling.rs"),
        format!("{SOURCE}/src/ipc.rs"),
        format!("{ARCHIVE}/bin/coordinator"),
        format!("{ARCHIVE}/bin/owner"),
    ] {
        let digest = a.digest_for(&entry)?;
        // The inner manifest uses absolute paths for artifacts and relative paths for sources.
        require(
            offline.lines().any(|l| {
                l.split_once("  ")
                    .is_some_and(|(d, p)| d == digest && Path::new(p).ends_with(&entry))
            }),
            "producer digest not verified before run",
        )?;
        if entry.contains("/bin/") {
            require(
                pre.lines().any(|l| {
                    l.split_once("  ")
                        .is_some_and(|(d, p)| d == digest && Path::new(p).ends_with(&entry))
                }),
                "producer digest missing from run preflight",
            )?;
        }
    }
    Ok(())
}
fn logs(a: &Archive<'_>, raw: &str, id: &Identity<'_>, lock: (u64, u64)) -> Result<()> {
    let co = a.incident("coordinator.log")?;
    let native = a.incident("pilot/native.log")?;
    let live = raw.trim_end().replacen("QUARANTINED:0:0:0", "LIVE", 1);
    require(
        one(&co, "SESSION_JOURNAL R2F LIVE ")? == format!("SESSION_JOURNAL {live}")
            && one(&co, "SESSION_JOURNAL R2F QUARANTINED:")?
                == format!("SESSION_JOURNAL {}", raw.trim_end()),
        "coordinator journal identity mismatch",
    )?;
    let ready = format!(
        " SESSION {} {} 0 WorkingSet P-PRESEND",
        id.coordinator, id.generation
    );
    require(
        co.lines().filter(|l| l.ends_with(&ready)).count() == 1,
        "coordinator selected wrong run path",
    )?;
    let rpc: Vec<_> = co
        .lines()
        .filter(|l| l.split_ascii_whitespace().nth(1) == Some("IPC"))
        .collect();
    require(
        rpc.len() == 1
            && rpc[0].split_ascii_whitespace().nth(2) == Some("SAMPLE")
            && rpc[0].ends_with("Ok(())"),
        "OPEN_DEVICE emitted or IPC evidence incomplete",
    )?;
    let rejected = "SAMPLER_BLOCKED pending=false reason=invalid or expired physical telemetry";
    let reaped = format!("REAPED pid={} status=exit status: 1", id.owner);
    ordered(
        &co,
        &[
            &live,
            rpc[0],
            rejected,
            "QUARANTINE charged=0 debt=0",
            raw.trim_end(),
            &reaped,
            "Error: \"invalid or expired physical telemetry\"",
        ],
    )?;
    require(
        one(&co, "REAPED ")?.eq(&reaped) && a.incident("exit.log")? == "coordinator_exit=1\n",
        "exit evidence mismatch",
    )?;
    require(
        one(&native, "SESSION ")? == format!("SESSION {} {} {}", id.token, id.boot, id.owner)
            && one(&native, "IDENTITY ")?
                == format!(
                    "IDENTITY {} {} {} {} {AC}",
                    id.coordinator, id.generation, id.owner, id.owner
                ),
        "native session identity mismatch",
    )?;
    require(
        one(&native, "LOCK_DOMAIN ")? == format!("LOCK_DOMAIN {} {}", lock.0, lock.1)
            && one(&native, "LOCK_INHERITED ")?.ends_with("CLOEXEC 1"),
        "permanent flock identity mismatch",
    )?;
    let service: Vec<_> = native
        .lines()
        .filter(|l| l.starts_with("SERVICE_"))
        .collect();
    require(
        service.len() == 2
            && service[0].starts_with("SERVICE_BEGIN SAMPLE 0 ")
            && service[1].starts_with("SERVICE_END SAMPLE 0 "),
        "unexpected or ambiguous native IPC operation",
    )?;
    let beg = one(&native, "SAMPLE_BEGIN ")?;
    let source: Vec<_> = native
        .lines()
        .filter(|l| l.starts_with("SOURCE "))
        .collect();
    let end = one(&native, "SAMPLE_END ")?;
    let ac: Vec<_> = source
        .first()
        .ok_or("missing AC result")?
        .split_ascii_whitespace()
        .collect();
    let b: Vec<_> = beg.split_ascii_whitespace().collect();
    let e: Vec<_> = end.split_ascii_whitespace().collect();
    require(
        ac.len() == 10
            && b.len() == 6
            && e.len() == 6
            && ac[6..] == ["2", "0", "ConfirmedOffline", "300a"]
            && source.len() == 4
            && b[2] == "1"
            && b[5] == AC
            && number(b[4])? == id.owner
            && [b[1], e[1], ac[1]]
                .iter()
                .all(|f| number(f).is_ok_and(|n| n == id.generation))
            && e[2] == "1"
            && e[3] == b[3]
            && e[5] == "0"
            && ac[2] == "1"
            && ac[3] == "0",
        "invalid first capture evidence",
    )?;
    let (start, ac_open, ac_end, stop) =
        (number(b[3])?, number(ac[4])?, number(ac[5])?, number(e[4])?);
    let read = one(&native, "AC_READ ")?;
    let read_fields: Vec<_> = read.split_ascii_whitespace().collect();
    require(
        start <= ac_open
            && ac_open <= ac_end
            && ac_end <= stop
            && stop - start <= 500_000_000
            && read_fields.len() == 7
            && number(read_fields[1])? == id.generation
            && read_fields[2] == "1"
            && number(read_fields[3])? >= ac_open
            && read_fields[4] == ac[5]
            && read_fields[5..] == ["2", "0"],
        "bad capture timing or raw read result",
    )?;
    for (i, row) in source.iter().enumerate().skip(1) {
        let f: Vec<_> = row.split_ascii_whitespace().collect();
        require(
            f.len() == 10
                && number(f[1])? == id.generation
                && f[2] == "1"
                && number(f[3])? == i as u64
                && f[4] == f[5]
                && number(f[4])? >= ac_end
                && number(f[5])? <= stop
                && f[6..] == ["0", "0", "Skipped", "-"],
            "bad skipped source sequence",
        )?;
    }
    ordered(
        &native,
        &[
            "vkCreateInstance layer callstack setup",
            "GPU pci=00000000:01:00.0",
            "PRESEND_ARMED 1 ",
            service[0],
            beg,
            read,
            source[0],
            source[1],
            source[2],
            source[3],
            end,
            service[1],
            "ERROR owner IPC disconnected",
            "QUARANTINE uncertain cleanup; no receipt",
        ],
    )?;
    require(
        !native.lines().any(|l| {
            l.starts_with("ADMIN_CLEAN")
                || l.starts_with("QUEUE_SUBMIT")
                || l.starts_with("PRESEND_FIRST")
                || l.starts_with("CLEANUP_")
                || l.starts_with("AUTH ")
                || l.split_ascii_whitespace()
                    .nth(1)
                    .is_some_and(|v| ["ALLOC", "CREATE", "SENT"].contains(&v))
        }),
        "contradictory exposure or cleanup evidence",
    )?;
    let last = a.incident("session-final-inspection.log")?;
    require(
        one(&last, "LOCK_RELEASED ")?
            == format!("LOCK_RELEASED dev={} inode={} mode=600", lock.0, lock.1)
            && one(&last, "CLEAN_PROOF_ABSENT")? == "CLEAN_PROOF_ABSENT",
        "missing historical lock/cleanup observation",
    )?;
    Ok(())
}

type ProcessProbe<'a> = &'a dyn Fn(&str, u64, u64) -> Result<bool>;
fn no_historical_process(boot: &str, pid: u64, start: u64) -> Result<bool> {
    if current_boot()? != boot {
        return Ok(true);
    }
    require(
        fs::read_to_string("/proc/1/comm").map_err(err)?.trim() == "systemd",
        "same-boot inspection requires the host PID namespace",
    )?;
    match fs::metadata(format!("/proc/{pid}")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(process_start(pid)? != start),
        Err(e) => Err(err(e)),
    }
}
fn proof(a: &Archive<'_>, dir: &Path, lock: &File, dead: ProcessProbe<'_>) -> Result<String> {
    let raw = read_record(dir, "session")?.ok_or("missing current journal")?;
    require(
        raw == a.incident("session-record.txt")?,
        "persistent journal differs from historical bytes",
    )?;
    require(
        read_record(dir, "cleanup-proof")?.is_none(),
        "unexpected existing CLEAN proof",
    )?;
    let id = identity(&raw)?;
    let m = lock.metadata().map_err(err)?;
    require(
        dead(id.boot, id.owner, id.owner_start)?
            && dead(id.boot, id.coordinator, id.coordinator_start)?,
        "historical process identity still exists",
    )?;
    source_edges(a)?;
    logs(a, &raw, &id, (m.dev(), m.ino()))?;
    let archive_digest = a.digest;
    let raw_hash = hash(raw.as_bytes())?;
    let co = a.digest_for(&format!("{ARCHIVE}/coordinator.log"))?;
    let native = a.digest_for(&format!("{ARCHIVE}/pilot/native.log"))?;
    let c = a.digest_for(&format!("{SOURCE}/owner.c"))?;
    let executor = a.digest_for(&format!("{ARCHIVE}/bin/coordinator"))?;
    let owner_bin = a.digest_for(&format!("{ARCHIVE}/bin/owner"))?;
    Ok(format!(
        "R2R ABORTED_NO_EXPOSURE\narchive={ARCHIVE}\nmanifest={archive_digest}\noriginal_sha256={raw_hash}\ncoordinator_log={co}\nnative_log={native}\nowner_source={c}\ncoordinator_binary={executor}\nowner_binary={owner_bin}\nadmin_cleanup=UNATTESTED\nowner_exit=1\ncharge=0 debt=0\nreason=CONFIRMED_OFFLINE_BEFORE_OPEN_DEVICE\nlock={}:{}\noriginal={}",
        m.dev(),
        m.ino(),
        raw.trim_end()
    ))
}
fn execute(
    root: &Path,
    dir: &Path,
    apply: bool,
    expected: &str,
    count: usize,
    dead: ProcessProbe<'_>,
) -> Result<String> {
    let lock = lock_existing(dir, apply)?;
    require(
        read_record(dir, PROOF)?.is_none(),
        "recovery already applied or proof already exists",
    )?;
    let a = Archive::verify(root, expected, count)?;
    let record = proof(&a, dir, &lock, dead)?;
    if apply {
        publish(dir, PROOF, &record)?;
    }
    Ok(record)
}
pub fn run(apply: bool) -> Result<()> {
    let dir = crate::session::Session::root();
    let result = execute(
        dir.parent().ok_or("missing laboratory")?,
        &dir,
        apply,
        PIN,
        196,
        &no_historical_process,
    );
    match result {
        Ok(record) => {
            println!(
                "{}\n{record}",
                if apply {
                    "RECOVERY_APPLIED"
                } else {
                    "RECOVERY_ELIGIBLE"
                }
            );
            Ok(())
        }
        Err(e) => {
            println!("RECOVERY_BLOCKED {e}");
            Err(e)
        }
    }
}
fn accept_overlay(
    root: &Path,
    dir: &Path,
    lock: &File,
    expected: &str,
    count: usize,
    dead: ProcessProbe<'_>,
) -> Result<bool> {
    let Some(terminal) = read_record(dir, PROOF)? else {
        return Ok(false);
    };
    let archive = Archive::verify(root, expected, count)?;
    require(
        terminal == format!("{}\n", proof(&archive, dir, lock, dead)?),
        "unverified historical recovery proof",
    )?;
    Ok(true)
}
pub fn adopted(dir: &Path, lock: &File) -> Result<bool> {
    let root = dir.parent().ok_or("missing laboratory")?;
    accept_overlay(root, dir, lock, PIN, 196, &no_historical_process)
}
#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
