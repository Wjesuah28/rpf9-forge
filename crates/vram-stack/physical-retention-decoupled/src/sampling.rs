use crate::{ipc::Owner, telemetry::TTL};
use physical_pools::{Result, err, require};
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_secs(1);
pub struct Kernel {
    cursor: String,
}
impl Kernel {
    pub fn new() -> Result<Self> {
        let (_, cursor) = Self::scan(&["-n", "1"])?;
        Ok(Self {
            cursor: cursor.ok_or("missing kernel cursor")?,
        })
    }
    fn scan(extra: &[&str]) -> Result<(bool, Option<String>)> {
        let output = Command::new("timeout")
            .args([
                "1s",
                "journalctl",
                "-k",
                "-b",
                "-q",
                "--no-pager",
                "--show-cursor",
                "-o",
                "short-monotonic",
            ])
            .args(extra)
            .output()
            .map_err(err)?;
        require(output.status.success(), "kernel journal unavailable")?;
        let rows = String::from_utf8(output.stdout).map_err(err)?;
        let cursor = rows
            .lines()
            .find_map(|l| l.strip_prefix("-- cursor: "))
            .map(str::to_owned);
        let fault = rows.lines().any(|l| l.contains("AE_TIME"));
        if fault {
            for l in rows.lines().filter(|l| l.contains("AE_TIME")) {
                println!("KERNEL {l}");
            }
        }
        Ok((fault, cursor))
    }
    pub fn check(&mut self) -> Result<()> {
        let (fault, cursor) = Self::scan(&["--after-cursor", &self.cursor])?;
        if let Some(c) = cursor {
            self.cursor = c;
        }
        require(!fault, "new kernel AE_TIME")
    }
}
#[derive(Clone, Copy)]
pub struct Snapshot {
    pub seq: u64,
    pub budget: u64,
    pub local: u64,
    pub nonlocal: u64,
    pub global: u64,
    pub temp: u64,
    pub live: u64,
}
pub struct Sampler {
    last: Option<(Instant, Instant, Snapshot)>,
    seq: u64,
    pending: bool,
    blocked: bool,
    pub reused: u64,
    pub kernel: Kernel,
}
impl Sampler {
    pub fn new() -> Result<Self> {
        Ok(Self {
            last: None,
            seq: 0,
            pending: false,
            blocked: false,
            reused: 0,
            kernel: Kernel::new()?,
        })
    }
    pub fn read(&mut self, owner: &mut Owner, force: bool) -> Result<Snapshot> {
        require(!self.pending && !self.blocked, "sampler unavailable")?;
        if let Err(e) = self.kernel.check() {
            owner.freeze();
            self.blocked = true;
            return Err(e);
        }
        if let Some((issued, done, s)) = self.last {
            if !force && issued.elapsed() < TTL {
                self.reused += 1;
                println!(
                    "CACHE {} {} {}",
                    s.seq,
                    issued.elapsed().as_nanos(),
                    self.reused
                );
                return Ok(s);
            }
            let wait = PERIOD.saturating_sub(done.elapsed());
            if !wait.is_zero() {
                let start = Instant::now();
                thread::sleep(wait);
                println!("BACKPRESSURE {} {}", s.seq, start.elapsed().as_nanos());
            }
        }
        if let Err(e) = self.kernel.check() {
            owner.freeze();
            self.blocked = true;
            return Err(e);
        }
        self.pending = true;
        let result = owner.capture_telemetry();
        let done = Instant::now();
        let issued = owner.freshness_anchor().unwrap_or(done);
        let result = (|| {
            let raw = result?;
            let snap = decode(&raw, owner.generation, self.seq + 1, issued.elapsed())?;
            self.kernel.check()?;
            require(
                issued.elapsed() <= TTL,
                "sample expired while observing kernel",
            )?;
            owner.ledger.captured(snap.seq, snap.live)?;
            Ok(snap)
        })();
        match result {
            Ok(s) => {
                self.pending = false;
                self.seq = s.seq;
                self.last = Some((issued, done, s));
                Ok(s)
            }
            Err(e) => {
                self.blocked = true;
                owner.freeze();
                if owner.usable {
                    self.pending = false;
                }
                println!("SAMPLER_BLOCKED pending={} reason={e}", self.pending);
                Err(e)
            }
        }
    }
}

pub fn decode(raw: &[u64], generation: u64, expected: u64, elapsed: Duration) -> Result<Snapshot> {
    let &[
        g,
        seq,
        start,
        end,
        ok,
        budget,
        local,
        nonlocal,
        global,
        temp,
        live,
    ] = raw
    else {
        return Err("invalid sample framing".into());
    };
    require(
        g == generation
            && seq == expected
            && start <= end
            && end - start <= 500_000_000
            && elapsed <= TTL
            && ok == 1
            && temp < 85
            && budget > 0
            && budget <= 6144 * (1 << 20)
            && local <= 6144 * (1 << 20)
            && global <= 6144 * (1 << 20)
            && live <= 256 * (1 << 20),
        "invalid or expired physical telemetry",
    )?;
    Ok(Snapshot {
        seq,
        budget,
        local,
        nonlocal,
        global,
        temp,
        live,
    })
}
