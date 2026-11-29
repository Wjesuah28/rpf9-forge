use crate::{
    session::{Session, process_start},
    telemetry::{AC_POWER, Anchor, Packet, TTL},
};
use physical_pools::{Result, err, require};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

pub struct Ac {
    child: Child,
    stream: UnixStream,
    replies: Receiver<String>,
    anchor: Option<Anchor>,
    generation: u64,
    token: String,
    seq: u64,
    last: Instant,
    pub issued: Option<Instant>,
    fault: bool,
    closed: bool,
    limit: Duration,
}
impl Ac {
    pub fn launch(
        exe: &Path,
        log: &Path,
        path: &str,
        session: &Session,
        generation: u64,
        limit: Duration,
    ) -> Result<Self> {
        session.reader_slot_available()?;
        let (local, remote) = UnixStream::pair().map_err(err)?;
        local.set_write_timeout(Some(limit)).map_err(err)?;
        let rx = local.try_clone().map_err(err)?;
        let child = Command::new(exe)
            .arg(generation.to_string())
            .arg(path)
            .env("RETENTION_SESSION", &session.token)
            .env("RETENTION_BOOT", session.boot())
            .env("RETENTION_LOCK_PATH", session.lock_path())
            .stdin(Stdio::from(session.lock_copy()?))
            .stdout(Stdio::from(OwnedFd::from(remote)))
            .stderr(Stdio::from(File::create_new(log).map_err(err)?))
            .spawn()
            .map_err(err)?;
        let (tx, replies) = mpsc::sync_channel(2);
        thread::spawn(move || {
            let mut reader = BufReader::new(rx);
            loop {
                let mut buf = Vec::new();
                match reader.by_ref().take(385).read_until(b'\n', &mut buf) {
                    Ok(n) if n > 0 && n <= 384 && buf.ends_with(b"\n") => (),
                    _ => break,
                }
                let Ok(line) = String::from_utf8(buf) else {
                    break;
                };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut self_ = Self {
            child,
            stream: local,
            replies,
            anchor: None,
            generation,
            token: session.token.clone(),
            seq: 0,
            last: Instant::now(),
            issued: None,
            fault: false,
            closed: false,
            limit,
        };
        let greeting = self_
            .replies
            .recv_timeout(Duration::from_secs(2))
            .map_err(err)?;
        let pid = self_.pid();
        require(
            greeting == format!("HELLO {pid}\n"),
            "invalid AC reader handshake",
        )?;
        session.record_reader(pid, process_start(pid)?)?;
        let earliest = Instant::now();
        self_.stream.write_all(b"START 0 0 0 0 0\n").map_err(err)?;
        let greeting = self_
            .replies
            .recv_timeout(Duration::from_secs(2))
            .map_err(err)?;
        self_.last = Instant::now();
        let native = greeting
            .strip_prefix("AC_READY ")
            .and_then(|s| s.strip_suffix('\n'))
            .ok_or("missing AC clock")?
            .parse::<u64>()
            .map_err(err)?;
        require(native > 0, "invalid AC clock")?;
        self_.anchor = Some(Anchor::new(native, earliest, self_.last));
        Ok(self_)
    }
    pub fn pid(&self) -> u64 {
        u64::from(self.child.id())
    }
    pub fn now(&self) -> Result<u64> {
        self.anchor.as_ref().ok_or("missing AC clock")?.upper()
    }
    pub fn request_stamp(&self) -> Result<u64> {
        self.anchor.as_ref().ok_or("missing AC clock")?.lower()
    }
    pub fn read(&mut self) -> Result<Packet> {
        require(
            !self.fault && !self.closed,
            "AC reader not reusable after fault or exit",
        )?;
        thread::sleep(Duration::from_secs(1).saturating_sub(self.last.elapsed()));
        let start = Instant::now();
        self.issued = Some(start);
        let result = self.read_inner(start);
        self.last = Instant::now();
        if result.is_err() {
            self.fault = true;
        }
        result
    }
    fn read_inner(&mut self, start: Instant) -> Result<Packet> {
        let q = Packet::request(
            &self.token,
            self.generation,
            self.seq,
            AC_POWER,
            self.request_stamp()?,
        );
        self.stream.write_all(q.wire().as_bytes()).map_err(err)?;
        for _ in 0..8 {
            let line = self
                .replies
                .recv_timeout(self.limit.saturating_sub(start.elapsed()))
                .map_err(err)?;
            let Ok(r) = Packet::parse(&line) else {
                continue;
            };
            if !r.same_request(&q, 'R') {
                continue;
            }
            require(
                start.elapsed() <= self.limit
                    && start.elapsed() <= TTL
                    && r.valid_window(q.begin, self.now()?)
                    && r.state != 3,
                "AC timeout, invalid monotonic window or late response",
            )?;
            self.seq = self.seq.checked_add(1).ok_or("AC sequence overflow")?;
            println!("AC_ACCEPTED {}", line.trim_end());
            return Ok(r);
        }
        Err("bounded AC protocol violations".into())
    }
    pub fn finish(&mut self, session: &Session) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        require(!self.fault, "AC owner outcome is uncertain")?;
        self.stream.write_all(b"FINISH\n").map_err(err)?;
        require(
            self.replies.recv_timeout(self.limit).map_err(err)? == "AC_EXIT 0\n",
            "uncertified AC close",
        )?;
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().map_err(err)? {
                require(status.success(), "AC reader exit failure")?;
                session.reader_exited(self.pid())?;
                self.closed = true;
                println!("AC_REAPED pid={} status=0", self.pid());
                return Ok(());
            }
            require(start.elapsed() <= self.limit, "AC reader exit unverified")?;
            thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Ac {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Write);
        if !self.closed {
            match self.child.try_wait() {
                Ok(Some(status)) => println!(
                    "AC_EXIT_WITHOUT_ATTESTATION pid={} status={status}",
                    self.pid()
                ),
                _ => println!("AC_EXIT_UNVERIFIED pid={} no replacement", self.pid()),
            }
        }
    }
}
