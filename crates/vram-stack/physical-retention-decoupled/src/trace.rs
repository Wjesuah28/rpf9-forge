use crate::{MIB, Result, Run, err, require};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Tick(u64),
    Add(u64, u64),
    Verify(u64),
    Retire(u64),
}
pub type Event = (u64, Action);

struct Plan {
    events: Vec<Event>,
    next: u64,
}
impl Plan {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            next: 0,
        }
    }
    fn add(&mut self, t: u64, n: u64) -> u64 {
        self.next += 1;
        self.events.push((t, Action::Add(self.next, n)));
        self.next
    }
}
pub fn build(label: &str, parent: u64) -> Result<Vec<Event>> {
    if label != "P" {
        return load(label, parent);
    }
    let mut plan = Plan::new();
    for t in [
        0, 250, 500, 750, 1000, 1250, 1500, 1750, 2000, 2250, 2500, 2750, 3000, 3250, 3500,
    ] {
        plan.events
            .push((t, Action::Tick(if t >= 3000 { 4750 } else { 0 })));
    }
    let a = plan.add(1500, 262144);
    let b = plan.add(1500, 131072);
    let c = plan.add(1500, 327680);
    plan.events.extend([
        (1750, Action::Verify(b)),
        (1750, Action::Verify(c)),
        (1750, Action::Retire(a)),
    ]);
    let d = plan.add(2000, 262144);
    for r in [b, c, d] {
        plan.events.push((2250, Action::Retire(r)));
    }
    let e = plan.add(2500, 393216);
    plan.events.push((2750, Action::Retire(e)));
    plan.events.sort_by_key(|e| e.0);
    Ok(plan.events)
}
pub fn save(path: &Path, events: &[Event]) -> Result<()> {
    let mut f = BufWriter::new(File::create_new(path).map_err(err)?);
    for (t, op) in events {
        writeln!(f, "{t} {op:?}").map_err(err)?;
    }
    f.flush().map_err(err)
}
pub(crate) fn replay(run: &mut Run, events: &[Event]) -> Result<()> {
    let service_start = run.clock.elapsed().as_nanos();
    let max = events
        .iter()
        .filter_map(|&(_, op)| {
            if let Action::Add(_, n) = op {
                Some(n)
            } else {
                None
            }
        })
        .max()
        .ok_or("empty workload")?;
    require(max <= 10 * MIB, "readback limit")?;
    run.init(max)?;
    for &(t, op) in events {
        run.at(t)?;
        run.mark("INPUT", format_args!("{op:?}"));
        match op {
            Action::Tick(pressure) => {
                run.synthetic_global = pressure;
                run.snapshot()?;
                run.maintenance()?;
            }
            Action::Add(id, n) => {
                run.add(id, n)?;
                run.batch(id, true, false)?;
            }
            Action::Verify(id) => {
                run.batch(id, false, false)?;
            }
            Action::Retire(id) => {
                run.batch(id, false, true)?;
                run.maintenance()?;
            }
        }
    }
    let service_end = run.clock.elapsed().as_nanos();
    run.mark(
        "SERVICE_TOTAL",
        format_args!(
            "{service_start} {service_end} {}",
            service_end - service_start
        ),
    );
    Ok(())
}
const MAX_INPUT: u64 = 65536;
const MAX_EVENTS: usize = 512;
const HISTORY: &str = "physical-retention-8.5C.2.oHpYJyxg";

fn specification(label: &str) -> Result<(u64, &'static str, &'static str)> {
    Ok(match label {
        "T1R" => (
            16,
            "660995de8c31fb5c25f9f55115c34a4b37777cfae94bc696b9773d0521386576",
            "matrix/T1R-16-r1-A/input.trace",
        ),
        "T2R" => (
            4,
            "5fb2b482544de3fa6dfaeb9320c35d0c2058d458fc35dd6ba035d6c1ae13ded5",
            "matrix/T2R-4-r1-A0/input.trace",
        ),
        "V1R" => (
            4,
            "6f9d2f666fe37053bce1501b595be395b9e209c6aca92a5cc453aae68d2a39c4",
            "",
        ),
        "V2R" => (
            16,
            "8a5a58da2b5745e567f62b11450e02d3d12e6acc88322d1dc4e44c8c084b7569",
            "",
        ),
        "T3R" => (
            16,
            "8d764bbfcb3b63929f6fd4c91ee6df8cacb58fec03544286835f000dba39a35f",
            "",
        ),
        _ => return Err("unknown historical workload".into()),
    })
}

fn load(label: &str, parent: u64) -> Result<Vec<Event>> {
    use std::io::Read;
    let (size, digest, historical) = specification(label)?;
    require(
        parent == size * MIB,
        "trace parent size differs from the sealed plan",
    )?;
    let component = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = if historical.is_empty() {
        component.join("fixtures").join(format!("{label}.trace"))
    } else {
        component
            .parent()
            .ok_or("missing laboratory")?
            .join(HISTORY)
            .join(historical)
    };
    let mut data = Vec::new();
    File::open(path)
        .map_err(err)?
        .take(MAX_INPUT + 1)
        .read_to_end(&mut data)
        .map_err(err)?;
    verify(&data, digest)
}

fn verify(data: &[u8], digest: &str) -> Result<Vec<Event>> {
    use std::process::{Command, Stdio};
    require(
        data.len() as u64 <= MAX_INPUT && data.ends_with(b"\n"),
        "oversize or truncated trace",
    )?;
    let mut hashing = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(err)?;
    let write_value = hashing
        .stdin
        .take()
        .ok_or("hash input missing")?
        .write_all(data);
    let result = hashing.wait_with_output().map_err(err)?;
    write_value.map_err(err)?;
    require(
        result.status.success()
            && result.stdout.split(|&b| b == b' ').next() == Some(digest.as_bytes()),
        "historical trace hash mismatch",
    )?;
    parse(std::str::from_utf8(data).map_err(err)?)
}

fn parse(s: &str) -> Result<Vec<Event>> {
    use std::collections::BTreeSet;
    let mut events = Vec::new();
    let mut active = BTreeSet::new();
    let mut previous = 0;
    let mut next_id = 1;
    let mut next_tick = 0;
    for line in s.lines() {
        require(events.len() < MAX_EVENTS, "trace event limit")?;
        let (time, event) = line.split_once(' ').ok_or("malformed trace record")?;
        let time: u64 = time.parse().map_err(err)?;
        let (name, params) = event.split_once('(').ok_or("missing trace action")?;
        let params = params.strip_suffix(')').ok_or("incomplete trace action")?;
        let number = |n: &str| n.parse::<u64>().map_err(err);
        require(
            time >= previous && time <= 60_000,
            "virtual timestamps out of order or bounds",
        )?;
        previous = time;
        let action = match name {
            "Tick" => {
                let n = number(params)?;
                require(time == next_tick && n <= 4800, "invalid tick")?;
                next_tick += 250;
                Action::Tick(n)
            }
            "Add" => {
                let (id, n) = params.split_once(", ").ok_or("missing allocation size")?;
                let (id, n) = (number(id)?, number(n)?);
                require(
                    id == next_id
                        && n > 0
                        && n <= 10 * MIB
                        && n.is_multiple_of(4)
                        && active.len() < 128
                        && active.insert(id),
                    "invalid add",
                )?;
                next_id += 1;
                Action::Add(id, n)
            }
            "Retire" => {
                let id = number(params)?;
                require(active.remove(&id), "invalid retire")?;
                Action::Retire(id)
            }
            "Verify" => {
                let id = number(params)?;
                require(active.contains(&id), "invalid verify")?;
                Action::Verify(id)
            }
            _ => return Err("unknown trace action".into()),
        };
        require(
            format!("{time} {action:?}") == line,
            "noncanonical trace syntax",
        )?;
        events.push((time, action));
    }
    require(
        next_id > 1 && active.is_empty() && next_tick > previous,
        "incomplete trace lifecycle",
    )?;
    Ok(events)
}

pub fn dry_run(out: &Path) -> Result<()> {
    std::fs::create_dir(out).map_err(err)?;
    let mut csv = BufWriter::new(File::create_new(out.join("dry-run.csv")).map_err(err)?);
    writeln!(
        csv,
        "row,workload,parent_mib,repetition,policy,events,requests,virtual_end_ms,sha256,source"
    )
    .map_err(err)?;
    let mut row = 0;
    for label in ["T1R", "T2R", "V1R", "V2R", "T3R"] {
        let (size, digest, historical) = specification(label)?;
        let events = load(label, size * MIB)?;
        save(&out.join(format!("{label}.trace")), &events)?;
        let inputs = events
            .iter()
            .filter(|e| matches!(e.1, Action::Add(..)))
            .count();
        let end = events.last().ok_or("empty trace")?.0;
        let orders: &[&[&str; 4]] = match label {
            "T1R" | "T2R" => &[&["A0", "A", "B", "B2"], &["B2", "B", "A", "A0"]],
            "V1R" | "T3R" => &[&["A0", "A", "B", "B2"]],
            _ => &[&["B2", "B", "A", "A0"]],
        };
        for (r, &policies) in orders.iter().enumerate() {
            for policy in policies {
                row += 1;
                let source = if historical.is_empty() {
                    "sealed_generator"
                } else {
                    "archived_trace"
                };
                writeln!(
                    csv,
                    "{row},{label},{size},{},{policy},{},{inputs},{end},{digest},{source}",
                    r + 1,
                    events.len()
                )
                .map_err(err)?;
            }
        }
    }
    csv.flush().map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_trace_rejects_unknown_overflow_truncation_mutation_and_bad_lifecycle() {
        let p = "0 Tick(0)\n0 Add(1, 4)\n0 Retire(1)\n";
        assert!(parse(p).is_ok());
        for x in [
            "0 Tick(0)\n0 Move(1)\n",
            "18446744073709551616 Tick(0)\n",
            "0 Tick(9999)\n",
            "0 Tick(0)\n0 Add(1, 4294967295)\n",
            "0 Tick(0)\n0 Retire(1)\n",
            "0 Tick(0)\n0 Add(1, 4)\n",
            "250 Tick(0)\n0 Tick(0)\n",
        ] {
            assert!(parse(x).is_err(), "{x}");
        }
        assert!(parse(&"0 Tick(0)\n".repeat(513)).is_err());
        assert!(verify(p.as_bytes(), "incorrect").is_err());
        assert!(verify(&p.as_bytes()[..p.len() - 1], "incorrect").is_err());
        assert!(verify(&vec![b'\n'; 65537], "incorrect").is_err());
        assert!(load("T1R", 4 * MIB).is_err());
    }
}
