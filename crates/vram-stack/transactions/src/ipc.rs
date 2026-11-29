use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};
use vram_transactions::{Backend, Command, Op, Reply, Result, ensure, stamp};

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn num(s: &str) -> Result<u64> {
    s.parse().map_err(err)
}
pub fn decode(c: Command, line: &str) -> Result<Reply> {
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    let [
        seq,
        op,
        rid,
        ticket,
        value,
        live,
        words,
        start,
        end,
        budget,
        local,
        global,
        temp,
        ac,
        t0,
        t1,
    ] = fields[..]
    else {
        return Err("bad ACK field count".into());
    };
    let denied = op == "DENIED";
    ensure(
        num(seq)? == c.seq
            && num(rid)? == c.rid
            && num(ticket)? == c.ticket
            && (op == c.op.label() || (c.op == Op::Alloc && denied)),
        "unmatched ACK",
    )?;
    let (start, end, t0, t1) = (num(start)?, num(end)?, num(t0)?, num(t1)?);
    ensure(
        start <= end && end <= t0 && t0 <= t1 && t1 - t0 <= 500_000_000,
        "invalid capture clock",
    )?;
    Ok(Reply {
        denied,
        value: num(value)?,
        live: num(live)?,
        words: num(words)?,
        budget: num(budget)?,
        local: num(local)?,
        global: num(global)?,
        temp: num(temp)?,
        ac: num(ac)?,
        service_ns: end - start,
    })
}

pub struct Owner {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    receipt: PathBuf,
    session: u64,
    faulted: bool,
    cap: u64,
}
impl Owner {
    pub fn start(exe: &Path, folder: &Path, workers: u64) -> Result<Self> {
        let mut mains = None;
        for p in fs::read_dir("/sys/class/power_supply").map_err(err)? {
            let p = p.map_err(err)?.path();
            if fs::read_to_string(p.join("type")).map_err(err)?.trim() == "Mains"
                && fs::read_to_string(p.join("online")).map_err(err)?.trim() == "1"
            {
                mains = Some(p.join("online"));
                break;
            }
        }
        let receipt = folder.join("owner-receipt.txt");
        ensure(!receipt.exists(), "receipt exists")?;
        let session = u64::from(std::process::id());
        let mut child = Process::new(exe)
            .arg(workers.to_string())
            .arg(mains.ok_or("external power unavailable")?)
            .arg(&receipt)
            .arg(session.to_string())
            .env("DISABLE_MANGOHUD", "1")
            .env("VK_LOADER_LAYERS_DISABLE", "~implicit~")
            .env_remove("VK_INSTANCE_LAYERS")
            .env_remove("VK_LOADER_LAYERS_ENABLE")
            .env_remove("VK_LOADER_LAYERS_ALLOW")
            .env_remove("MANGOHUD")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create_new(folder.join("native.log")).map_err(err)?)
            .spawn()
            .map_err(err)?;
        let stdout = child.stdout.take().ok_or("missing pipe")?;
        let input = child.stdin.take();
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut owner = Self {
            child,
            input,
            lines,
            receipt,
            session,
            faulted: false,
            cap: workers,
        };
        if owner.lines.recv_timeout(Duration::from_secs(5)).as_deref() != Ok("READY") {
            owner.faulted = true;
            let cleanup = owner.shutdown();
            return Err(format!("no owner handshake; cleanup={cleanup:?}"));
        }
        Ok(owner)
    }
}
impl Backend for Owner {
    fn exchange(&mut self, c: Command) -> Result<Reply> {
        let result = (|| {
            let w = self.input.as_mut().ok_or("closed owner")?;
            writeln!(
                w,
                "{} {} {} {} {} {}",
                c.seq,
                c.op.label(),
                c.rid,
                c.ticket,
                c.bytes,
                c.charge
            )
            .map_err(err)?;
            w.flush().map_err(err)?;
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(4))
                .map_err(err)?;
            println!("{} event=WIRE raw={line}", stamp());
            decode(c, &line)
        })();
        self.faulted |= result.is_err();
        result
    }
    fn shutdown(&mut self) -> Result<()> {
        drop(self.input.take());
        let start = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().map_err(err)? {
                break status;
            }
            if start.elapsed() > Duration::from_secs(6) {
                self.child.kill().map_err(err)?;
                self.child.wait().map_err(err)?;
                return Err("owner shutdown timeout".into());
            }
            thread::sleep(Duration::from_millis(5));
        };
        let receipt = fs::read_to_string(&self.receipt).map_err(err)?;
        let f: Vec<_> = receipt.split_whitespace().collect();
        ensure(
            f.len() == 5
                && f[0] == "CLEAN"
                && num(f[1])? == self.session
                && num(f[2])? <= self.cap
                && num(f[2])? == num(f[3])?
                && f[4] == "0",
            "missing destruction evidence",
        )?;
        println!(
            "{} event=OWNER_EXIT status={status} receipt={}",
            stamp(),
            receipt.trim()
        );
        ensure(self.faulted || status.success(), "owner failed at shutdown")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ack_correlates_operation_and_identity() {
        let c = Command {
            seq: 7,
            op: Op::Alloc,
            rid: 2,
            ticket: 101,
            bytes: 42,
            charge: 42,
        };
        let good = "7 ALLOC 2 101 42 42 0 10 11 500 20 80 49 1 12 13";
        assert!(decode(c, good).is_ok());
        for broken in [
            good.replace("7 ALLOC", "6 ALLOC"),
            good.replace("2 101", "1 101"),
            good.replace("2 101", "2 100"),
            good.replace("ALLOC", "FREE"),
            good.replace("12 13", "14 13"),
            format!("{good} extra"),
        ] {
            assert!(decode(c, &broken).is_err());
        }
    }
}
