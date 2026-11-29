use crate::{
    ac::Ac,
    ledger::Ledger,
    session::{Session, process_start},
    telemetry::{NVML_MEMORY, NVML_TEMP, Packet, TELEMETRY_PUBLICATION, VULKAN_BUDGET},
};
use physical_pools::{Key, Result, err, require};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
fn read_num(s: &str) -> Result<u64> {
    s.parse().map_err(err)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Sent,
    Done,
    Consumed,
    CancelledUnsubmitted,
}
impl Stage {
    fn tag(self) -> &'static str {
        match self {
            Self::Sent => "SENT",
            Self::Done => "DONE",
            Self::Consumed => "CONSUMED",
            Self::CancelledUnsubmitted => "CANCELLED_UNSUBMITTED",
        }
    }
}
pub struct Authority(Rc<()>);
pub struct Receipt {
    seal: Rc<()>,
    key: Key,
    stage: Stage,
}

pub struct Flight {
    authority: Authority,
    next: Option<Stage>,
    last: u64,
    current: Option<Key>,
}
impl Flight {
    pub fn new(authority: Authority) -> Self {
        Self {
            authority,
            next: None,
            last: 0,
            current: None,
        }
    }
    pub fn prepare(&mut self, key: Key) -> Result<()> {
        require(
            self.current.is_none()
                && key.batch > self.last
                && key.queue == 0
                && key.fence == key.batch,
            "invalid or occupied flight",
        )?;
        self.last = key.batch;
        self.current = Some(key);
        self.next = Some(Stage::Sent);
        Ok(())
    }
    pub fn accept(&mut self, receipt: Receipt) -> Result<Key> {
        require(
            Rc::ptr_eq(&self.authority.0, &receipt.seal),
            "untrusted receipt origin",
        )?;
        require(
            self.current == Some(receipt.key)
                && (self.next == Some(receipt.stage)
                    || (self.next == Some(Stage::Sent)
                        && receipt.stage == Stage::CancelledUnsubmitted)),
            "mismatched flight or stage",
        )?;
        self.next = match receipt.stage {
            Stage::Sent => Some(Stage::Done),
            Stage::Done => Some(Stage::Consumed),
            Stage::Consumed | Stage::CancelledUnsubmitted => {
                self.current = None;
                None
            }
        };
        Ok(receipt.key)
    }
    pub fn idle(&self) -> bool {
        self.current.is_none()
    }
}

struct Launch<'a> {
    state: &'a Path,
    sample: Duration,
    command: Duration,
    fixture: Option<&'a str>,
    validate: bool,
    diagnostic: bool,
    consultation: bool,
    presend: bool,
    owner: u64,
    generation: u64,
    ac: &'a str,
}

pub struct Owner {
    child: Child,
    ac_reader: Option<Ac>,
    fault: bool,
    capture: Vec<Packet>,
    input: Option<UnixStream>,
    session: Session,
    sample_deadline: Duration,
    command_deadline: Duration,
    clean_verified: bool,
    accredited: bool,
    replies: mpsc::Receiver<String>,
    pub owner: u64,
    pub generation: u64,
    pub base: Instant,
    pub ledger: Ledger,
    pub usable: bool,
    diagnostic: bool,
    guarded: bool,
    continued: bool,
    consulted: bool,
    device_requested: bool,
    device_ready: bool,
    presend: bool,
    pub injected_cancel: Option<u64>,
    seal: std::rc::Rc<()>,
}
impl Owner {
    pub fn start(
        path: &Path,
        folder: &Path,
        validate: bool,
        diagnostic: bool,
        presend: bool,
    ) -> Result<Self> {
        require(!(diagnostic && presend), "diagnostic cannot arm a pilot")?;
        let ac = "/sys/class/power_supply/ADP1/online";
        let owner = u64::from(std::process::id());
        let mut seed = [0; 8];
        std::fs::File::open("/dev/urandom")
            .map_err(err)?
            .read_exact(&mut seed)
            .map_err(err)?;
        let generation = u64::from_ne_bytes(seed).max(1);
        Self::launch(
            path,
            folder,
            Launch {
                state: &Session::root(),
                sample: Duration::from_millis(500),
                command: Duration::from_secs(3),
                fixture: None,
                validate,
                diagnostic,
                consultation: true,
                presend,
                owner,
                generation,
                ac,
            },
        )
    }
    fn launch(path: &Path, folder: &Path, config: Launch<'_>) -> Result<Self> {
        let Launch {
            owner,
            generation,
            ac,
            validate,
            diagnostic,
            presend,
            ..
        } = config;
        let session = Session::acquire(config.state, owner, generation)?;
        if config.fixture.is_none() {
            require(
                std::fs::read_to_string("/sys/class/power_supply/ADP1/type")
                    .map_err(err)?
                    .trim()
                    == "Mains",
                "unexpected Mains source",
            )?;
        }
        let (local, remote) = UnixStream::pair().map_err(err)?;
        local.set_write_timeout(Some(config.command)).map_err(err)?;
        let rx = local.try_clone().map_err(err)?;
        let mut command = Command::new(path);
        if validate {
            command.env("RETENTION_VALIDATE", "1");
        } else {
            command.env_remove("RETENTION_VALIDATE");
        }
        if let Some(mode) = config.fixture {
            command.env("RETENTION_FIXTURE", mode);
        }
        let child = command
            .arg(owner.to_string())
            .arg(generation.to_string())
            .arg(ac)
            .arg(if diagnostic {
                "diagnostic"
            } else if presend {
                "presend-pilot"
            } else {
                "pilot"
            })
            .env("RETENTION_SESSION", &session.token)
            .env("RETENTION_BOOT", session.boot())
            .env("RETENTION_LOCK_PATH", session.lock_path())
            .env("DISABLE_MANGOHUD", "1")
            .env_remove("MANGOHUD")
            .env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json")
            .env("VK_LOADER_LAYERS_DISABLE", "~implicit~")
            .env("VK_LOADER_DEBUG", "layer")
            .env_remove("VK_ADD_DRIVER_FILES")
            .env_remove("VK_ICD_FILENAMES")
            .env_remove("VK_INSTANCE_LAYERS")
            .env_remove("VK_ADD_LAYER_PATH")
            .env_remove("VK_LOADER_LAYERS_ENABLE")
            .env_remove("VK_LOADER_LAYERS_ALLOW")
            .stdin(Stdio::from(session.lock_copy()?))
            .stdout(Stdio::from(OwnedFd::from(remote)))
            .stderr(std::fs::File::create_new(folder.join("native.log")).map_err(err)?)
            .spawn()
            .map_err(err)?;
        // Drop the Command's duplicate of the remote socket before waiting for EOF.
        drop(command);
        let (tx, replies) = mpsc::sync_channel(4);
        thread::spawn(move || {
            let mut reader = BufReader::new(rx);
            loop {
                let mut bytes = Vec::new();
                match reader.by_ref().take(1025).read_until(b'\n', &mut bytes) {
                    Ok(n) if n > 0 && n <= 1024 && bytes.ends_with(b"\n") => {}
                    _ => break,
                }
                let Ok(line) = String::from_utf8(bytes) else {
                    break;
                };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut result = Self {
            child,
            ac_reader: None,
            fault: false,
            capture: Vec::new(),
            input: Some(local),
            session,
            sample_deadline: config.sample,
            command_deadline: config.command,
            clean_verified: false,
            accredited: false,
            replies,
            owner,
            generation,
            base: Instant::now(),
            ledger: Ledger::default(),
            usable: true,
            diagnostic,
            guarded: config.consultation,
            continued: false,
            consulted: false,
            device_requested: false,
            device_ready: false,
            presend,
            injected_cancel: None,
            seal: Rc::new(()),
        };
        let hello = result.line("HELLO")?;
        require(hello == [result.pid()], "invalid inherited owner handshake")?;
        let pid = result.pid();
        result.session.owner_started(pid, process_start(pid)?)?;
        result.send("START", [0; 5])?;
        if config.fixture.is_none()
            || config.fixture == Some("file_only")
            || config.fixture.is_some_and(|f| f.starts_with("decoupled_"))
        {
            let reader = path.with_file_name("ac-reader");
            result.ac_reader = Some(Ac::launch(
                &reader,
                &folder.join("ac-reader.log"),
                ac,
                &result.session,
                generation,
                result.sample_deadline,
            )?);
        }
        Ok(result)
    }
    pub fn line(&self, tag: &str) -> Result<Vec<u64>> {
        let line = self
            .replies
            .recv_timeout(Duration::from_secs(4))
            .map_err(err)?;
        let mut fields = line.split_ascii_whitespace();
        require(fields.next() == Some(tag), "unexpected owner reply")?;
        fields.map(read_num).collect()
    }
    pub fn pid(&self) -> u64 {
        u64::from(self.child.id())
    }
    pub fn identity(&self) -> [u64; 3] {
        [self.owner, self.generation, self.pid()]
    }
    fn send(&mut self, verb: &str, a: [u64; 5]) -> Result<()> {
        let w = self.input.as_mut().ok_or("closed owner input")?;
        writeln!(w, "{verb} {} {} {} {} {}", a[0], a[1], a[2], a[3], a[4]).map_err(err)?;
        w.flush().map_err(err)
    }
    pub fn consult(&mut self) -> Result<bool> {
        require(
            self.guarded && !self.consulted && self.usable,
            "consultation unavailable",
        )?;
        self.consulted = true;
        if let Some(reader) = &mut self.ac_reader {
            let result = reader.read();
            if result.as_ref().is_ok_and(Packet::online) {
                self.send("CONTINUE", [0; 5])?;
                self.continued = true;
                return Ok(true);
            }
            self.freeze();
            self.send("CONSULT_CLOSE", [0; 5])?;
            let detail = result
                .as_ref()
                .map(Packet::wire)
                .unwrap_or_else(|e| e.clone());
            let closed = self.advisory_receipt(
                "CONSULT_CLOSED",
                "CONSULTATIVE_CLOSED",
                0,
                &detail,
                self.command_deadline,
            );
            result?;
            closed?;
            return Ok(false);
        }
        #[cfg(test)]
        {
            thread::sleep(Duration::from_secs(1));
            let result = self.consult_inner(Instant::now());
            if result.is_err() {
                self.usable = false;
            }
            result
        }
        #[cfg(not(test))]
        Err("missing dedicated AC reader".into())
    }
    #[cfg(test)]
    fn consult_inner(&mut self, start: Instant) -> Result<bool> {
        self.send("CONSULT", [0; 5])?;
        let line = self
            .replies
            .recv_timeout(self.sample_deadline.saturating_sub(start.elapsed()))
            .map_err(err)?;
        require(
            start.elapsed() <= self.sample_deadline,
            "consultation supervisor deadline exceeded",
        )?;
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        let [
            tag,
            owner,
            generation,
            pid,
            token,
            beg,
            end,
            status,
            code,
            errno,
            value,
        ] = words.as_slice()
        else {
            return Err("invalid consultation reply".into());
        };
        require(
            *tag == "CONSULT_RESULT"
                && [read_num(owner)?, read_num(generation)?, read_num(pid)?] == self.identity()
                && *token == self.session.token,
            "unauthorized consultation result",
        )?;
        let (beg, end) = (read_num(beg)?, read_num(end)?);
        let valid_hex =
            |v: &str, n: usize| v.len() == 2 * n && v.bytes().all(|b| b.is_ascii_hexdigit());
        let code = code.parse::<i32>().map_err(err)?;
        let errno = read_num(errno)?;
        require(
            end >= beg && end - beg <= 500_000_000,
            "consultation physical deadline exceeded",
        )?;
        let detail = match (*status, code, errno, *value) {
            ("ConfirmedOnline", 2, 0, "310a") => true,
            ("ConfirmedOffline", 2, 0, "300a") => false,
            ("OpenError" | "ReadError", -1, e, "-") if e > 0 => false,
            ("InvalidValue", n, 0, v)
                if (0..=32).contains(&n)
                    && (if n == 0 {
                        v == "-"
                    } else {
                        valid_hex(v, n as usize)
                    }) =>
            {
                false
            }
            _ => return Err("ambiguous or invalid consultation response".into()),
        };
        println!("AUTHORIZED_CONSULT {}", line.trim_end());
        if detail {
            thread::sleep(Duration::from_secs(1));
            self.send("CONTINUE", [0; 5])?;
            self.continued = true;
            Ok(true)
        } else {
            let limit = self.sample_deadline.saturating_sub(start.elapsed());
            self.advisory_receipt(
                "CONSULT_CLOSED",
                "CONSULTATIVE_CLOSED",
                0,
                line.trim_end(),
                limit,
            )?;
            Ok(false)
        }
    }

    fn advisory_receipt(
        &mut self,
        tag: &str,
        phase: &str,
        mask: u64,
        evidence: &str,
        limit: Duration,
    ) -> Result<()> {
        let reply = self.replies.recv_timeout(limit).map_err(err)?;
        let expected = format!(
            "{tag} {} {} {} {} {mask}",
            self.owner,
            self.generation,
            self.pid(),
            self.session.token
        );
        require(
            reply.trim_end() == expected,
            "invalid authorized administrative receipt",
        )?;
        self.wait_success()?;
        println!("ADMIN_PHYSICAL_CLOSED {expected}");
        self.finish_reader()?;
        self.session.finish_advisory(
            phase,
            mask,
            &format!("{evidence}\nowner_exit=0\n{expected}"),
        )?;
        self.accredited = true;
        println!("ADVISORY_RECEIPT_VERIFIED {expected}");
        Ok(())
    }

    pub fn can_close_administrative(&self) -> bool {
        self.guarded
            && self.continued
            && self.usable
            && !self.device_requested
            && self.ledger.remaining() == (0, 0)
            && self.ledger.prepared == 0
            && self.ledger.debt == 0
    }
    pub fn close_administrative(&mut self, why: &str) -> Result<()> {
        require(
            self.can_close_administrative(),
            "administrative closure not authorized",
        )?;
        self.send("ADMIN_CLOSE", [0; 5])?;
        let result = self.advisory_receipt(
            "ADMIN_CLOSED",
            "ABORTED_NO_EXPOSURE",
            12,
            why,
            self.command_deadline,
        );
        if result.is_err() {
            self.usable = false;
        }
        result
    }
    fn finish_reader(&mut self) -> Result<()> {
        if let Some(ac) = &mut self.ac_reader {
            ac.finish(&self.session)?;
        }
        Ok(())
    }

    pub fn freeze(&mut self) {
        self.fault = true;
        self.capture.clear();
    }

    pub fn is_frozen(&self) -> bool {
        self.fault
    }

    pub fn freshness_anchor(&self) -> Option<Instant> {
        self.ac_reader.as_ref().and_then(|r| r.issued)
    }

    fn capture_fresh(&self) -> Result<bool> {
        let ac = self.ac_reader.as_ref().ok_or("missing AC authority")?;
        let now = ac.now()?;
        Ok(self.capture.len() == 4 && self.capture.iter().all(|p| p.valid_window(0, now)))
    }

    fn telemetry_exchange(&mut self, q: &Packet, tag: char) -> Result<Packet> {
        require(self.usable && !self.fault, "telemetry control unavailable")?;
        let start = Instant::now();
        let result = (|| {
            let transport = self
                .input
                .as_mut()
                .ok_or("missing telemetry control socket")?;
            transport.write_all(q.wire().as_bytes()).map_err(err)?;
            let reply = self
                .replies
                .recv_timeout(self.sample_deadline.saturating_sub(start.elapsed()))
                .map_err(err)?;
            require(
                start.elapsed() <= self.sample_deadline,
                "owner telemetry deadline exceeded",
            )?;
            let r = Packet::parse(&reply)?;
            require(
                r.same_request(q, tag) && r.complete == 1,
                "uncertain owner telemetry reply",
            )?;
            println!(
                "TELEMETRY_CONTROL {} duration_ns={} {}",
                q.source,
                start.elapsed().as_nanos(),
                reply.trim_end()
            );
            Ok(r)
        })();
        if result.is_err() {
            self.usable = false;
            self.freeze();
        }
        result
    }

    pub fn capture_telemetry(&mut self) -> Result<Vec<u64>> {
        let result = self.capture_inner();
        if result.is_err() {
            self.freeze();
        }
        result
    }
    fn capture_inner(&mut self) -> Result<Vec<u64>> {
        require(!self.fault, "session frozen for retirement")?;
        let Some(ac) = self.ac_reader.as_mut() else {
            #[cfg(test)]
            return self.command("SAMPLE", [0; 5], "SAMPLE");
            #[cfg(not(test))]
            return Err("missing dedicated telemetry reader".into());
        };
        let mut ac = ac.read()?;
        require(ac.online(), "external power not confirmed")?;
        ac.verb = 'E';
        let acknowledged = self.telemetry_exchange(&ac, 'A')?;
        let mut expected = ac.clone();
        expected.verb = 'A';
        require(expected == acknowledged, "AC evidence echo mismatch")?;
        let mut captured = vec![ac.clone()];
        for source in [NVML_TEMP, NVML_MEMORY, VULKAN_BUDGET] {
            let ac_reader = self.ac_reader.as_ref().ok_or("missing AC clock")?;
            let q = Packet::request(
                &self.session.token,
                self.generation,
                ac.seq,
                source,
                ac_reader.request_stamp()?,
            );
            let r = self.telemetry_exchange(&q, 'R')?;
            let ac_reader = self.ac_reader.as_ref().ok_or("missing AC clock")?;
            require(
                r.state == 1
                    && r.code == 0
                    && r.errno == 0
                    && r.valid_window(q.begin, ac_reader.now()?),
                "invalid or stale component of physical capture",
            )?;
            captured.push(r);
        }
        self.capture = captured;
        require(self.capture_fresh()?, "oldest physical source expired")?;
        let ac_reader = self.ac_reader.as_ref().ok_or("missing AC clock")?;
        let q = Packet::request(
            &self.session.token,
            self.generation,
            ac.seq,
            TELEMETRY_PUBLICATION,
            ac_reader.request_stamp()?,
        );
        let published = self.telemetry_exchange(&q, 'R')?;
        let ac_reader = self.ac_reader.as_ref().ok_or("missing AC clock")?;
        require(
            published.state == 1
                && published.code == 0
                && published.errno == 0
                && published.begin == ac.begin
                && published.valid_window(0, ac_reader.now()?)
                && self.capture_fresh()?,
            "physical capture expired at publication",
        )?;
        let t = &self.capture[1];
        let m = &self.capture[2];
        let b = &self.capture[3];
        Ok(vec![
            self.generation,
            ac.seq,
            ac.begin,
            published.end,
            1,
            b.values[0],
            b.values[1],
            b.values[2],
            m.values[0],
            t.values[0],
            published.values[0],
        ])
    }

    pub fn command(&mut self, verb: &str, args: [u64; 5], reply: &str) -> Result<Vec<u64>> {
        require(self.usable, "unusable owner transport")?;
        let retirement = matches!(
            verb,
            "STOP"
                | "WAIT"
                | "CONSUME"
                | "RETRACT"
                | "CAN_DESTROY"
                | "DESTROY"
                | "FREE"
                | "CLOSE"
                | "RETIRE_CLOSE"
        );
        require(
            !self.fault || retirement,
            "exposure frozen after telemetry fault",
        )?;
        if self.ac_reader.is_some()
            && matches!(verb, "OPEN_DEVICE" | "PREP" | "ALLOC" | "BIND" | "RUN")
            && !self.capture_fresh()?
        {
            self.freeze();
            return Err("stale coordinator exposure ticket".into());
        }
        if self.guarded {
            match verb {
                "OPEN_DEVICE" => {
                    require(
                        self.continued && !self.diagnostic && !self.device_requested,
                        "device request rejected",
                    )?;
                    self.device_requested = true;
                }
                "SAMPLE" | "SAMPLE_SEAL" => {
                    require(self.continued, "consultation cannot sample physical budget")?
                }
                _ => require(self.device_ready, "consultative path cannot expose work")?,
            }
        }
        if verb == "RETRACT" {
            self.ledger.prepare_retract(args[0])?;
        }
        self.ledger.request(verb, args)?;
        let start = self.base.elapsed().as_nanos();
        let result = (|| {
            self.send(verb, args)?;
            let line = self
                .replies
                .recv_timeout(if matches!(verb, "SAMPLE" | "SAMPLE_SEAL") {
                    self.sample_deadline
                } else {
                    self.command_deadline
                })
                .map_err(err)?;
            let mut fields = line.split_ascii_whitespace();
            let tag = fields.next().ok_or("empty reply")?;
            if tag == "DENIED"
                && matches!(verb, "SAMPLE" | "ALLOC" | "PREP")
                && matches!(fields.next(), Some("1" | "2"))
                && fields.next().is_none()
            {
                return Err("owner denied exposure or sample".into());
            }
            if matches!(verb, "RUN" | "RETRACT") && tag == "CANCELLED_UNSUBMITTED" {
                let expected = [
                    self.owner.to_string(),
                    self.generation.to_string(),
                    self.pid().to_string(),
                    self.session.token.clone(),
                    args[0].to_string(),
                    "0".into(),
                    "1".into(),
                ];
                require(
                    expected.iter().all(|value| fields.next() == Some(value)),
                    "invalid cancellation receipt",
                )?;
                let injected = match fields.next() {
                    None => false,
                    Some("INJECTED_SECOND")
                        if self.presend && args[0] == 1 && fields.next().is_none() =>
                    {
                        true
                    }
                    _ => return Err("invalid cancellation reason or unarmed pilot".into()),
                };
                self.ledger.cancel(args[0])?;
                if injected {
                    self.injected_cancel = Some(args[0]);
                }
                println!("CANCEL_RECEIPT_VERIFIED {}", line.trim_end());
                return Ok(Vec::new());
            }
            require(tag == reply, "unexpected owner response")?;
            let values: Vec<u64> = fields.map(read_num).collect::<Result<_>>()?;
            let identity = self.identity();
            if matches!(verb, "RUN" | "WAIT" | "CONSUME") {
                let [owner, generation, _, batch, fence] = values.as_slice() else {
                    return Err("bad flight evidence shape".into());
                };
                require(
                    [*owner, *generation, *batch, *fence]
                        == [self.owner, self.generation, args[0], args[0]]
                        && values[2] == 0,
                    "flight origin mismatch",
                )?;
            }
            self.ledger.ack(verb, args, &values, identity)?;
            if self.guarded && verb == "OPEN_DEVICE" {
                require(values == [1], "invalid device receipt")?;
                self.device_ready = true;
            }
            Ok(values)
        })();
        if let Err(e) = &result
            && e != "owner denied exposure or sample"
        {
            self.usable = false;
        }
        let end = self.base.elapsed().as_nanos();
        println!(
            "{start} IPC {verb} {} {} {end} {:?}",
            args[0],
            end - start,
            result.as_ref().map(|_| ())
        );
        result
    }
    pub fn ack(&mut self, name: &str, id: u64) -> Result<()> {
        let values = self.command(name, [id, 0, 0, 0, 0], name)?;
        require(values.first() == Some(&id), "unmatched ack")
    }
    fn verify_clean(&mut self, v: &[u64]) -> Result<()> {
        self.ledger
            .clean(v, self.identity(), if self.diagnostic { 12 } else { 15 })?;
        self.clean_verified = true;
        Ok(())
    }
    pub fn close_session(&mut self) -> Result<Vec<u64>> {
        require(!self.fault, "global CLEAN barred for telemetry fault")?;
        let close = self.command("CLOSE", [0; 5], "CLEAN")?;
        self.verify_clean(&close)?;
        self.finish()?;
        Ok(close)
    }
    pub fn drain(&mut self, reconcile: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        require(self.usable, "cannot request verified drain")?;
        let start = self.base.elapsed().as_nanos();
        let result = self.drain_inner(reconcile);
        if result.is_err() {
            self.usable = false;
        }
        let end = self.base.elapsed().as_nanos();
        println!("{start} IPC DRAIN 0 {} {end} {:?}", end - start, result);
        result
    }
    fn drain_inner(&mut self, reconcile: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        self.drain_receipts()?;
        reconcile(self)?;
        let clean = self.close_session()?;
        println!("DRAIN_AUTHORIZED_CLEAN {clean:?}");
        Ok(())
    }
    fn drain_receipts(&mut self) -> Result<()> {
        require(self.ledger.idle(), "uncertain queue cannot be drained")?;
        self.send("DRAIN", [0; 5])?;
        let limit = Instant::now() + self.command_deadline;
        // 512 buffer slots + 511 allocation slots + terminal receipt.
        for _ in 0..=1024 {
            let line = self
                .replies
                .recv_timeout(limit.saturating_duration_since(Instant::now()))
                .map_err(err)?;
            let mut fields = line.split_ascii_whitespace();
            let kind = fields.next().ok_or("empty drain receipt")?;
            let v: Vec<u64> = fields.map(read_num).collect::<Result<_>>()?;
            println!("DRAIN_RECEIPT {line}");
            if kind == "DRAINED" {
                require(
                    v == self.identity() && self.ledger.remaining() == (0, 0),
                    "incomplete drain receipts",
                )?;
                return Ok(());
            }
            let identity = self.identity();
            self.ledger
                .release(kind, *v.first().ok_or("missing drain id")?, &v, identity)?;
        }
        Err("too many drain receipts".into())
    }
    pub fn retire_after_fault(&mut self, gate: &mut Flight) -> Result<()> {
        require(
            self.fault && self.usable,
            "no isolated control authority for retirement",
        )?;
        if self.can_close_administrative() {
            return self.close_administrative("telemetry refused before OPEN_DEVICE");
        }
        require(self.device_ready, "device opening uncertain")?;
        require(
            self.command("STOP", [0; 5], "STOP")? == [1],
            "owner did not seal exposure",
        )?;
        if let Some(key) = gate.current {
            if gate.next == Some(Stage::Sent) {
                require(
                    self.ledger.prepared < key.batch && self.ledger.idle(),
                    "submission outcome ambiguous",
                )?;
                require(
                    self.command("RETRACT", [key.batch, 0, 0, 0, 0], "CANCELLED_UNSUBMITTED")?
                        .is_empty(),
                    "missing no-submit certificate",
                )?;
                gate.accept(Receipt {
                    seal: self.seal.clone(),
                    key,
                    stage: Stage::CancelledUnsubmitted,
                })?;
            } else {
                if gate.next == Some(Stage::Done) {
                    let done = self.evidence("WAIT", [key.batch, 0, 0, 0, 0], Stage::Done, key)?;
                    gate.accept(done)?;
                }
                let consumed =
                    self.evidence("CONSUME", [key.batch, 0, 0, 0, 0], Stage::Consumed, key)?;
                gate.accept(consumed)?;
            }
        }
        self.drain_receipts()?;
        let physical = self.command("RETIRE_CLOSE", [0; 5], "PHYSICAL_CLOSED")?;
        self.ledger
            .physical_closed(&physical, self.identity(), 15)?;
        self.wait_success()?;
        self.session
            .record_retirement(&physical, self.ledger.debt)?;
        println!(
            "PHYSICAL_RETIREMENT_VERIFIED debt={} reader_exit_not_attested",
            self.ledger.debt
        );
        // These receipts explicitly do not prove reconciliation or final AC ownership.
        Ok(())
    }
    pub fn channel(&self) -> Authority {
        Authority(self.seal.clone())
    }
    pub fn dispatch(&mut self, gate: &mut Flight, key: Key, args: [u64; 5]) -> Result<Stage> {
        require(
            key.owner == self.owner
                && key.generation == self.generation
                && key.batch == args[0]
                && key.fence == args[3],
            "dispatch identity mismatch",
        )?;
        gate.prepare(key)?;
        let receipt = self.evidence("RUN", args, Stage::Sent, key)?;
        let stage = receipt.stage;
        gate.accept(receipt)?;
        Ok(stage)
    }
    pub fn evidence(
        &mut self,
        name: &str,
        args: [u64; 5],
        stage: Stage,
        k: Key,
    ) -> Result<Receipt> {
        let result = self.command(name, args, stage.tag())?;
        if name == "RUN" && result.is_empty() {
            return Ok(Receipt {
                seal: self.seal.clone(),
                key: k,
                stage: Stage::CancelledUnsubmitted,
            });
        }
        let &[owner, generation, queue, batch, fence] = result.as_slice() else {
            return Err("bad evidence shape".into());
        };
        let observed = Key {
            owner,
            generation,
            queue,
            batch,
            fence,
        };
        require(observed == k, "invalid fence evidence")?;
        Ok(Receipt {
            seal: self.seal.clone(),
            key: observed,
            stage,
        })
    }
    fn finish(&mut self) -> Result<()> {
        require(self.clean_verified, "CLEAN not accredited")?;
        self.wait_success()?;
        self.finish_reader()?;
        self.session.finish()?;
        self.accredited = true;
        Ok(())
    }
    fn wait_success(&mut self) -> Result<()> {
        let deadline = Instant::now() + self.command_deadline;
        loop {
            if let Some(status) = self.child.try_wait().map_err(err)? {
                println!("OWNER_EXIT pid={} status={status}", self.pid());
                require(status.success(), "owner exit failed")?;
                return Ok(());
            }
            require(Instant::now() < deadline, "owner exit timeout")?;
            thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(input) = self.input.take() {
            let _ = input.shutdown(std::net::Shutdown::Write);
        }
        if !self.accredited {
            let (buffers, allocations) = self.ledger.remaining();
            if let Err(e) = self.session.unclean(buffers, allocations, self.ledger.debt) {
                eprintln!("JOURNAL_UPDATE_FAILED {e}");
            }
        }
        let start = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    println!("REAPED pid={} status={status}", self.pid());
                    break;
                }
                Ok(None) if start.elapsed() < Duration::from_millis(200) => {
                    thread::sleep(Duration::from_millis(5))
                }
                _ => {
                    println!("EXIT_UNVERIFIED pid={} no replacement", self.pid());
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_tuple_without_private_origin_is_rejected() {
        let id = Key {
            owner: 1,
            generation: 101,
            queue: 0,
            batch: 1,
            fence: 1,
        };
        let seal = Rc::new(());
        let mut flight = Flight::new(Authority(seal.clone()));
        let make = |key, stage| Receipt {
            seal: seal.clone(),
            key,
            stage,
        };
        flight.prepare(id).unwrap();
        assert!(
            flight
                .accept(Receipt {
                    seal: Rc::new(()),
                    key: id,
                    stage: Stage::CancelledUnsubmitted
                })
                .is_err()
        );
        assert!(
            flight
                .accept(Receipt {
                    seal: Rc::new(()),
                    key: id,
                    stage: Stage::Sent
                })
                .is_err()
        );
        assert!(flight.accept(make(id, Stage::Done)).is_err());
        assert!(
            flight
                .accept(make(Key { fence: 2, ..id }, Stage::Sent))
                .is_err()
        );
        assert!(
            flight
                .accept(make(
                    Key {
                        generation: 100,
                        ..id
                    },
                    Stage::Sent
                ))
                .is_err()
        );
        flight.accept(make(id, Stage::Sent)).unwrap();
        assert!(flight.accept(make(id, Stage::Sent)).is_err());
        assert!(
            flight
                .accept(make(
                    Key {
                        batch: 2,
                        fence: 2,
                        ..id
                    },
                    Stage::Done
                ))
                .is_err()
        );
        assert!(
            flight
                .prepare(Key {
                    batch: 2,
                    fence: 2,
                    ..id
                })
                .is_err()
        );
        assert!(
            flight
                .accept(Receipt {
                    seal: Rc::new(()),
                    key: id,
                    stage: Stage::Done
                })
                .is_err()
        );
        flight.accept(make(id, Stage::Done)).unwrap();
        assert!(flight.accept(make(id, Stage::Done)).is_err());
        flight.accept(make(id, Stage::Consumed)).unwrap();
        assert!(flight.prepare(id).is_err());
        assert!(flight.idle());
    }
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod process_tests;

#[cfg(test)]
#[path = "decoupled_tests.rs"]
mod decoupled_tests;
