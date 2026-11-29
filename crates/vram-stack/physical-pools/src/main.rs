#![forbid(unsafe_code)]
use memory_pool::Fit;
use physical_pools::{Key, Protocol, Result, err, require};
use pool_vulkan_adapter::{Adapter, BlockId, Class, Config, Placement, Preference, Requirements};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use vram_reservations::{Manager, Pending, Request, Snapshot};

const MIB: u64 = 1 << 20;
const CAP: u64 = 256 * MIB;
const STAGING: u64 = MIB;
fn read_num(v: &str) -> Result<u64> {
    v.parse().map_err(err)
}

struct Owner {
    child: Child,
    input: ChildStdin,
    replies: mpsc::Receiver<String>,
    owner: u64,
    generation: u64,
    base: Instant,
}
impl Owner {
    fn start(path: &Path, folder: &Path) -> Result<Self> {
        let ac = std::fs::read_dir("/sys/class/power_supply")
            .map_err(err)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                std::fs::read_to_string(p.join("type")).is_ok_and(|s| s.trim() == "Mains")
                    && std::fs::read_to_string(p.join("online")).is_ok_and(|s| s.trim() == "1")
            })
            .ok_or("external power missing")?
            .join("online");
        let owner = u64::from(std::process::id());
        let generation = 1u64;
        let mut child = Command::new(path)
            .arg(owner.to_string())
            .arg(generation.to_string())
            .arg(ac)
            .env("DISABLE_MANGOHUD", "1")
            .env_remove("MANGOHUD")
            .env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json")
            .env("VK_LOADER_LAYERS_DISABLE", "~implicit~")
            .env("VK_LOADER_DEBUG", "layer")
            .env_remove("VK_ADD_DRIVER_FILES")
            .env_remove("VK_INSTANCE_LAYERS")
            .env_remove("VK_ADD_LAYER_PATH")
            .env_remove("VK_LOADER_LAYERS_ENABLE")
            .env_remove("VK_LOADER_LAYERS_ALLOW")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create_new(folder.join("native.log")).map_err(err)?)
            .spawn()
            .map_err(err)?;
        let input = child.stdin.take().ok_or("no input pipe")?;
        let stdout = child.stdout.take().ok_or("no output pipe")?;
        let (tx, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            replies,
            owner,
            generation,
            base: Instant::now(),
        })
    }
    fn line(&self, tag: &str) -> Result<Vec<u64>> {
        let line = self
            .replies
            .recv_timeout(Duration::from_secs(4))
            .map_err(err)?;
        let mut fields = line.split_ascii_whitespace();
        require(fields.next() == Some(tag), "unexpected owner reply")?;
        fields.map(read_num).collect()
    }
    fn command(&mut self, verb: &str, args: [u64; 5], reply: &str) -> Result<Vec<u64>> {
        let t = Instant::now();
        let [a, b, c, d, e] = args;
        writeln!(self.input, "{verb} {a} {b} {c} {d} {e}").map_err(err)?;
        self.input.flush().map_err(err)?;
        let val = self.line(reply)?;
        println!(
            "{} IPC {verb} {a} {}",
            self.base.elapsed().as_nanos(),
            t.elapsed().as_nanos()
        );
        Ok(val)
    }
    fn ack(&mut self, name: &str, id: u64) -> Result<()> {
        require(
            self.command(name, [id, 0, 0, 0, 0], name)? == [id],
            "unmatched resource receipt",
        )
    }
    fn evidence(&mut self, name: &str, args: [u64; 5], reply: &str, k: Key) -> Result<Key> {
        let result = self.command(name, args, reply)?;
        require(
            result == [k.owner, k.generation, k.queue, k.batch, k.fence],
            "invalid fence evidence",
        )?;
        Ok(k)
    }
    fn finish(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(status) = self.child.try_wait().map_err(err)? {
                return require(status.success(), "owner exit failed");
            }
            require(Instant::now() < deadline, "owner exit timeout")?;
            thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|x| x.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
struct Spec {
    size: u64,
    align: u64,
    bits: u32,
    kind: u32,
    heap: u32,
    required: bool,
    preferred: bool,
}
struct Tracked {
    memory: u64,
    offset: u64,
    nominal: u64,
    occupied: u64,
    parent: Option<BlockId>,
    retired: bool,
}
struct Charge {
    bytes: u64,
    pending: Pending,
}
struct Run {
    owner: Owner,
    protocol: Protocol,
    manager: Manager,
    generation: u64,
    live: BTreeMap<u64, Tracked>,
    charges: BTreeMap<u64, Charge>,
    parents: BTreeMap<BlockId, u64>,
    spans: BTreeSet<(u64, u64)>,
    next_memory: u64,
    parent_size: u64,
    mode: String,
    staging: u64,
}
impl Run {
    fn stats(&mut self) -> Result<()> {
        let instant = Instant::now();
        let result = self.owner.command("STAT", [0; 5], "STAT")?;
        let &[budget, local, nonlocal, global, temp, physical] = result.as_slice() else {
            return Err("bad STAT".into());
        };
        require(
            temp < 85 && physical == self.charge(),
            "owner charge or temperature mismatch",
        )?;
        self.generation = self.generation.checked_add(1).ok_or("telemetry overflow")?;
        self.manager
            .publish(
                Snapshot {
                    generation: self.generation,
                    captured_at: instant,
                    budget_bytes: budget,
                    local_used_bytes: local,
                    global_used_bytes: global,
                },
                &[],
            )
            .map_err(err)?;
        let m = self.protocol.metadata();
        let useful: u64 = self.live.values().map(|x| x.nominal).sum();
        let retired: u64 = self
            .live
            .values()
            .filter(|x| x.retired)
            .map(|x| x.occupied)
            .sum();
        let internal: u64 = self.live.values().map(|x| x.occupied - x.nominal).sum();
        let (mut external, mut largest, mut empty) = (0, 0, 0);
        for parent in self.parents.keys() {
            let mut blocks: Vec<_> = self
                .live
                .values()
                .filter(|x| x.parent == Some(*parent))
                .map(|x| (x.offset, x.occupied))
                .collect();
            blocks.sort_unstable();
            empty += usize::from(blocks.is_empty());
            let (mut end, mut free, mut max) = (0, 0, 0);
            for (at, len) in blocks {
                require(at >= end, "overlapping intervals")?;
                let gap = at - end;
                free += gap;
                max = max.max(gap);
                end = at + len;
            }
            let tail = self.parent_size.checked_sub(end).ok_or("parent range")?;
            free += tail;
            max = max.max(tail);
            external += free - max;
            largest = largest.max(max);
        }
        println!(
            "{} SNAP {budget} {local} {nonlocal} {global} {temp} {physical} {useful} {retired} {internal} {external} {largest} {} {} {empty} {}",
            self.owner.base.elapsed().as_nanos(),
            self.live.len(),
            self.parents.len(),
            m.peak_entries
        );
        self.protocol.verify()
    }
    fn charge(&self) -> u64 {
        self.charges.values().map(|c| c.bytes).sum()
    }
    fn physical_alloc(&mut self, size: u64, kind: u32, binding: u64) -> Result<u64> {
        self.stats()?;
        require(size <= CAP - self.charge(), "physical cap")?;
        let id = self
            .next_memory
            .checked_add(1)
            .ok_or("memory ID overflow")?;
        self.next_memory = id;
        let pending = self
            .manager
            .reserve(Request::Essential, size)
            .map_err(err)?;
        // Insert before sending. On an ambiguous response the charge remains in this ledger.
        self.charges.insert(
            id,
            Charge {
                bytes: size,
                pending,
            },
        );
        println!(
            "{} RESERVED {id} {size} binding={binding}",
            self.owner.base.elapsed().as_nanos()
        );
        require(
            self.owner.command(
                "ALLOC",
                [id, size, u64::from(kind), binding, self.charge()],
                "ALLOC",
            )? == [id],
            "unmatched ALLOC",
        )?;
        self.manager
            .confirm(self.charges[&id].pending.id())
            .map_err(err)?;
        println!(
            "{} CONFIRMED {id} {size}",
            self.owner.base.elapsed().as_nanos()
        );
        Ok(id)
    }
    fn physical_free(&mut self, id: u64) -> Result<()> {
        let ref_id = self
            .charges
            .get(&id)
            .ok_or("unmatched charge")?
            .pending
            .id();
        self.owner.ack("FREE", id)?;
        self.manager.release(ref_id).map_err(err)?;
        self.charges.remove(&id);
        println!("{} UNCHARGED {id}", self.owner.base.elapsed().as_nanos());
        Ok(())
    }
    fn prepare(&mut self, id: u64, nominal: u64) -> Result<Spec> {
        let pat = 0x852b0000 + id;
        let result = self
            .owner
            .command("PREP", [id, nominal, pat, 0, 0], "REQ")?;
        let &[rid, size, align, bits, kind, heap, required, preferred] = result.as_slice() else {
            return Err("bad requirements".into());
        };
        require(
            rid == id
                && size >= nominal
                && align.is_power_of_two()
                && kind < 32
                && heap < 16
                && bits <= u64::from(u32::MAX)
                && bits & (1 << kind) != 0
                && required <= 1
                && preferred <= 1,
            "invalid requirements",
        )?;
        println!(
            "{} REQUIRE {id} {nominal} {size} {align} {bits} {kind} {heap} {required} {preferred}",
            self.owner.base.elapsed().as_nanos()
        );
        Ok(Spec {
            size,
            align,
            bits: bits as u32,
            kind: kind as u32,
            heap: heap as u32,
            required: required == 1,
            preferred: preferred == 1,
        })
    }
    fn init(&mut self) -> Result<()> {
        let s = self.prepare(0, STAGING)?;
        let m = self.physical_alloc(s.size, s.kind, 1)?;
        require(
            self.owner.command("BIND", [0, m, 0, STAGING, 0], "BIND")? == [0],
            "staging BIND",
        )?;
        self.staging = m;
        Ok(())
    }
    fn add(&mut self, id: u64, nominal: u64) -> Result<()> {
        let s = self.prepare(id, nominal)?;
        let t = Instant::now();
        let a = self.protocol.insert(Requirements {
            nominal,
            physical: s.size,
            alignment: s.align,
            memory_type_bits: s.bits,
            memory_type: s.kind,
            heap: s.heap,
            class: Class::Buffer,
            requires_dedicated: s.required || self.mode == "A",
            prefers_dedicated: s.preferred,
            resource: id,
            owner: self.owner.owner,
        })?;
        println!(
            "{} PLACE {id} {}",
            self.owner.base.elapsed().as_nanos(),
            t.elapsed().as_nanos()
        );
        let (m, offset, occupied, parent) = match a.placement {
            Placement::Pool(r) => {
                let m = if let Some(&m) = self.parents.get(&r.parent) {
                    println!(
                        "{} PARENT_REUSE {m} {id}",
                        self.owner.base.elapsed().as_nanos()
                    );
                    m
                } else {
                    let m = self.physical_alloc(self.parent_size, s.kind, 0)?;
                    self.parents.insert(r.parent, m);
                    println!(
                        "{} PARENT {m} {}",
                        self.owner.base.elapsed().as_nanos(),
                        self.parent_size
                    );
                    m
                };
                if !self.spans.insert((m, r.offset)) {
                    println!(
                        "{} OFFSET_REUSE {m} {id} {}",
                        self.owner.base.elapsed().as_nanos(),
                        r.offset
                    );
                }
                (m, r.offset, r.occupied, Some(r.parent))
            }
            Placement::Dedicated { bytes } => {
                (self.physical_alloc(bytes, s.kind, id + 1)?, 0, bytes, None)
            }
        };
        require(
            self.owner
                .command("BIND", [id, m, offset, nominal, 0], "BIND")?
                == [id],
            "buffer BIND",
        )?;
        self.protocol.bind(id)?;
        self.live.insert(
            id,
            Tracked {
                memory: m,
                offset,
                nominal,
                occupied,
                parent,
                retired: false,
            },
        );
        self.stats()
    }
    fn gpu(&mut self, id: u64, fill: bool, retire: bool) -> Result<()> {
        let k = self.protocol.prepare(&[id])?;
        println!(
            "{} PREPARED {} {id}",
            self.owner.base.elapsed().as_nanos(),
            k.batch
        );
        let sent =
            self.owner
                .evidence("RUN", [k.batch, id, u64::from(fill), k.fence, 0], "SENT", k)?;
        self.protocol.sent(sent)?;
        if retire {
            self.protocol.retire(id)?;
            self.live.get_mut(&id).ok_or("retired id")?.retired = true;
            require(
                self.protocol.reclaim(id).is_err() && self.protocol.may_destroy(id).is_err(),
                "premature reclaim gate",
            )?;
            if let Some(p) = self.live[&id].parent {
                require(
                    self.protocol.remove_parent(p).is_err(),
                    "premature parent free",
                )?;
            }
            println!(
                "{} RETIRED_PENDING {id} {}",
                self.owner.base.elapsed().as_nanos(),
                self.live[&id].occupied
            );
            self.stats()?;
        }
        let done = self
            .owner
            .evidence("WAIT", [k.batch, 0, 0, 0, 0], "DONE", k)?;
        self.protocol.completed(done)?;
        if retire {
            require(
                self.protocol.reclaim(id).is_err(),
                "reclaim without destruction",
            )?;
        }
        let consumed = self
            .owner
            .evidence("CONSUME", [k.batch, 0, 0, 0, 0], "CONSUMED", k)?;
        self.protocol.consumed(consumed)?;
        println!(
            "{} CONSUMED {} {id}",
            self.owner.base.elapsed().as_nanos(),
            k.batch
        );
        Ok(())
    }
    fn remove(&mut self, id: u64) -> Result<()> {
        let x = self.live.get(&id).ok_or("unknown tracked resource")?;
        if !x.retired {
            self.protocol.retire(id)?;
        }
        self.protocol.may_destroy(id)?;
        self.owner.ack("DESTROY", id)?;
        let t = Instant::now();
        self.protocol.destroyed(id)?;
        self.protocol.reclaim(id)?;
        println!(
            "{} RECLAIM {id} {}",
            self.owner.base.elapsed().as_nanos(),
            t.elapsed().as_nanos()
        );
        let x = self.live.remove(&id).ok_or("resource tracking")?;
        if x.parent.is_none() {
            self.physical_free(x.memory)?;
        } else if !self.live.values().any(|r| r.parent == x.parent) {
            println!(
                "{} RETAIN_EMPTY {}",
                self.owner.base.elapsed().as_nanos(),
                x.memory
            );
        }
        self.stats()
    }
    fn close(&mut self) -> Result<()> {
        require(self.live.is_empty(), "live resources at closure")?;
        for (p, m) in std::mem::take(&mut self.parents) {
            self.protocol.remove_parent(p)?;
            self.physical_free(m)?;
        }
        self.owner.ack("DESTROY", 0)?;
        self.physical_free(self.staging)?;
        self.stats()?;
        let s = self.manager.status().map_err(err)?;
        require(
            s.pending_bytes == 0 && s.confirmed_bytes == 0 && self.protocol.metadata().parents == 0,
            "nonempty ledger",
        )?;
        let v = self.owner.command("CLOSE", [0; 5], "CLEAN")?;
        let &[alloc, free, create, destroy, bytes] = v.as_slice() else {
            return Err("bad receipt".into());
        };
        require(alloc == free && create == destroy, "unbalanced API counts")?;
        self.owner.finish()?;
        println!(
            "{} CLEAN {alloc} {free} {create} {destroy} {bytes}",
            self.owner.base.elapsed().as_nanos()
        );
        Ok(())
    }
}
fn trace(run: &mut Run, workers: usize) -> Result<()> {
    let start = Instant::now();
    let sizes = [256, 128, 128, 192, 256, 64, 256, 96, 192, 128];
    let requests = Mutex::new(Vec::new());
    let gate = Barrier::new(workers);
    thread::scope(|s| {
        for worker in 0..workers {
            let (q, b) = (&requests, &gate);
            s.spawn(move || {
                b.wait();
                for i in (worker..sizes.len()).step_by(workers) {
                    let begin = Instant::now();
                    let mut q = q.lock().expect("request queue");
                    q.push((i as u64 + 1, sizes[i] * 1024, begin.elapsed().as_nanos()));
                }
            });
        }
    });
    let mut queued = requests.into_inner().map_err(err)?;
    queued.sort_unstable_by_key(|x| x.0);
    for &(id, _, wait) in &queued {
        println!("{} MUTEX {id} {wait}", run.owner.base.elapsed().as_nanos());
    }
    run.init()?;
    for &(id, size, _) in &queued[..6] {
        run.add(id, size)?;
        run.gpu(id, true, false)?;
    }
    for id in [1, 3, 5] {
        run.gpu(id, false, true)?;
        run.remove(id)?;
    }
    for &(id, size, _) in &queued[6..] {
        run.add(id, size)?;
        run.gpu(id, true, false)?;
    }
    for id in [2, 4, 6, 7, 8, 9, 10] {
        run.gpu(id, false, false)?;
        run.remove(id)?;
    }
    println!(
        "{} CYCLE {}",
        run.owner.base.elapsed().as_nanos(),
        start.elapsed().as_nanos()
    );
    run.close()
}
fn main() -> Result<()> {
    let a: Vec<_> = std::env::args().collect();
    require(a.len() == 6, "owner result_dir A|B|C parent_mib workers")?;
    let workers = a[5].parse::<usize>().map_err(err)?;
    let mib = read_num(&a[4])?;
    require(
        matches!(workers, 1 | 2 | 4)
            && matches!(mib, 4 | 16 | 64)
            && matches!(a[3].as_str(), "A" | "B" | "C"),
        "matrix config",
    )?;
    let path = Path::new(&a[2]);
    std::fs::create_dir(path).map_err(err)?;
    let owner = Owner::start(Path::new(&a[1]), path)?;
    let ready = owner.line("READY")?;
    let &[oid, device_generation, kind, heap, granularity, max_alloc] = ready.as_slice() else {
        return Err("invalid handshake".into());
    };
    require(
        oid == owner.owner
            && device_generation == owner.generation
            && kind < 32
            && heap < 16
            && max_alloc >= 12,
        "incompatible owner",
    )?;
    let cfg = Config {
        fit: if a[3] == "C" { Fit::Best } else { Fit::First },
        parent_size: mib * MIB,
        max_parents: ((CAP - STAGING) / (mib * MIB)) as usize,
        max_dedicated_bytes: CAP,
        max_records: 64,
        queues: 1,
        memory_type: kind as u32,
        heap: heap as u32,
        granularity,
        preference: Preference::UsePool,
    };
    let protocol = Protocol::new(Adapter::new(cfg).map_err(err)?, oid, device_generation)?;
    let mut run = Run {
        owner,
        protocol,
        manager: Manager::new().map_err(err)?,
        generation: 0,
        live: BTreeMap::new(),
        charges: BTreeMap::new(),
        parents: BTreeMap::new(),
        next_memory: 0,
        spans: BTreeSet::new(),
        parent_size: mib * MIB,
        mode: a[3].clone(),
        staging: 0,
    };
    if let Err(e) = trace(&mut run, workers) {
        run.protocol.quarantine();
        eprintln!(
            "QUARANTINE: {e} retained_bytes={} physical teardown unverified",
            run.charge()
        );
        // A failed session never returns its pending tickets to a reusable manager.
        std::mem::forget(run.manager.clone());
        for (_, c) in std::mem::take(&mut run.charges) {
            std::mem::forget(c);
        }
        return Err(e);
    }
    Ok(())
}
