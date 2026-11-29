#![forbid(unsafe_code)]

use std::io::{self, BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, thread};
use vram_reservations::Snapshot;
use vulkan_imv::{
    Backend, Coordinator, FrameBatch, ImageRequirements, Priority, QueueFamilies, Targets,
    Timelines, VRAM_TTL,
};

const QUERY_INTERVAL: Duration = Duration::from_millis(125);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const SAFETY_TIMEOUT: Duration = Duration::from_millis(1500);

struct Pipe(ChildStdin);

impl Pipe {
    fn command(&mut self, message: &str) -> io::Result<()> {
        self.0.write_all(message.as_bytes())
    }

    fn init(&mut self, targets: &Targets) -> io::Result<()> {
        let [color, depth] = targets.images;
        self.command(&format!(
            "INIT {} {} {} {} {} {}\n",
            color.parent,
            color.offset,
            color.memory_type,
            depth.parent,
            depth.offset,
            depth.memory_type,
        ))
    }
}

impl Backend for Pipe {
    fn submit_frame_batch(&mut self, batch: &FrameBatch) -> io::Result<()> {
        use std::fmt::Write as _;
        let mut message = format!(
            "SUBMIT_FRAME_BATCH {} {}",
            batch.last_use.transfer, batch.last_use.graphics
        );
        if let Some(acquire) = batch.acquire {
            write!(
                message,
                " {} {} {}",
                acquire.from, acquire.to, acquire.wait_transfer
            )
            .unwrap();
        } else {
            message.push_str(" 0 0 0");
        }
        write!(message, " {}", batch.uploads.len()).unwrap();
        for upload in &batch.uploads {
            write!(
                message,
                " {} {} {} {} {}",
                upload.priority as u8,
                upload.slab,
                upload.parent,
                upload.parent_bytes,
                upload.offset,
            )
            .unwrap();
        }
        message.push('\n');
        self.command(&message)
    }

    fn release_parent(&mut self, parent: u64) -> io::Result<()> {
        self.command(&format!("RELEASE_PARENT {parent}\n"))
    }
}

enum Event {
    Owner(String),
    Safety(String),
    OwnerClosed,
    SafetyClosed,
}

fn read_inputs(owner: impl io::Read + Send + 'static) -> mpsc::Receiver<Event> {
    let (send, receive) = mpsc::channel();
    let owner_send = send.clone();
    thread::spawn(move || {
        for line in BufReader::new(owner).lines().map_while(Result::ok) {
            if owner_send.send(Event::Owner(line)).is_err() {
                return;
            }
        }
        let _ = owner_send.send(Event::OwnerClosed);
    });
    thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if send.send(Event::Safety(line)).is_err() {
                return;
            }
        }
        let _ = send.send(Event::SafetyClosed);
    });
    receive
}

struct Run {
    start: Instant,
    coordinator: Option<Coordinator>,
    targets: Option<Targets>,
    ac: Option<u64>,
    sensors: Option<(u64, u64)>,
    clock: Option<(u64, Instant)>,
    pending_query: Option<(u64, Instant)>,
    next_query: Instant,
    last_query_id: u64,
    last_capture: Option<Instant>,
    completed: Timelines,
    submitted: u64,
    retired: u64,
    cancelled_p2: u64,
    frames: u64,
    stopping: Option<String>,
    pending_init: bool,
    initialized: bool,
    draining: bool,
    shutdown: bool,
    report: bool,
    deadline: Instant,
}

impl Run {
    fn new(start: Instant, frames: u64) -> Self {
        Self {
            start,
            coordinator: None,
            targets: None,
            ac: None,
            sensors: None,
            clock: None,
            pending_query: None,
            next_query: start,
            last_query_id: 0,
            last_capture: None,
            completed: Timelines::default(),
            submitted: 0,
            retired: 0,
            cancelled_p2: 0,
            frames,
            stopping: None,
            pending_init: false,
            initialized: false,
            draining: false,
            shutdown: false,
            report: false,
            deadline: start + CONTROL_TIMEOUT,
        }
    }

    fn safety(&mut self, line: &str) -> Result<(), String> {
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        match words.as_slice() {
            ["AC", "1", captured] => self.ac = Some(number(captured)?),
            ["SENSORS", captured, bytes] => {
                self.sensors = Some((number(captured)?, number(bytes)?))
            }
            ["STOP", reason] => self.stop(reason),
            _ => return Err(format!("mensaje de seguridad inválido: {line}")),
        }
        Ok(())
    }

    fn captured(&self, ns: u64) -> Option<Instant> {
        let (owner_ns, sent_at) = self.clock?;
        // The owner took its CLOCK_MONOTONIC reading after we sent the query.
        // Map the monitor's timestamps to a lower bound on the capture time.
        if ns >= owner_ns {
            sent_at.checked_add(Duration::from_nanos(ns - owner_ns))
        } else {
            sent_at.checked_sub(Duration::from_nanos(owner_ns - ns))
        }
    }

    fn stop(&mut self, reason: &str) {
        if self.stopping.is_none() {
            self.stopping = Some(reason.into());
            self.deadline = Instant::now() + CONTROL_TIMEOUT;
        }
    }

    fn owner(&mut self, now: Instant, line: &str) -> Result<(), String> {
        if line.starts_with("REPORT ") && self.shutdown && !self.report {
            println!("{}", line.trim_start_matches("REPORT "));
            self.report = true;
            return Ok(());
        }
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        match words.as_slice() {
            [
                "READY",
                transfer,
                graphics,
                span,
                alignment,
                c_size,
                c_align,
                c_type,
                d_size,
                d_align,
                d_type,
            ] if self.coordinator.is_none() => {
                let families = QueueFamilies {
                    transfer: number(transfer)?,
                    graphics: number(graphics)?,
                };
                self.targets = Some(
                    Targets::place([
                        ImageRequirements {
                            bytes: number(c_size)?,
                            alignment: number(c_align)?,
                            memory_type: number(c_type)?,
                        },
                        ImageRequirements {
                            bytes: number(d_size)?,
                            alignment: number(d_align)?,
                            memory_type: number(d_type)?,
                        },
                    ])
                    .map_err(debug)?,
                );
                self.coordinator = Some(
                    Coordinator::new(self.start, families, number(span)?, number(alignment)?)
                        .map_err(debug)?,
                );
            }
            ["BUDGET", id, bytes, local, captured] => {
                let (generation, queried_at) = self
                    .pending_query
                    .take()
                    .ok_or("presupuesto sin consulta")?;
                if number::<u64>(id)? != generation {
                    return Err("respuesta de presupuesto fuera de orden".into());
                }
                self.clock = Some((number(captured)?, queried_at));
                if let Some((at, global_used_bytes)) = self
                    .sensors
                    .and_then(|(ns, used)| Some((self.captured(ns)?, used)))
                {
                    let captured_at = at.min(queried_at);
                    if captured_at >= self.start
                        && now.duration_since(captured_at) <= VRAM_TTL
                        && self.last_capture.is_none_or(|prev| {
                            captured_at.duration_since(prev) >= Duration::from_millis(1)
                        })
                    {
                        let result = self
                            .coordinator
                            .as_mut()
                            .ok_or("owner sin READY")?
                            .publish_budget(
                                now,
                                Snapshot {
                                    generation,
                                    captured_at,
                                    budget_bytes: number(bytes)?,
                                    local_used_bytes: number(local)?,
                                    global_used_bytes,
                                },
                            );
                        self.last_capture = Some(captured_at);
                        if let Err(error) = result {
                            eprintln!("Presupuesto no admitido: {error:?}");
                        }
                    }
                }
            }
            ["INITIALIZED"] if self.pending_init && !self.initialized => self.initialized = true,
            ["COMPLETE", transfer, graphics] => {
                self.completed = Timelines {
                    transfer: number(transfer)?,
                    graphics: number(graphics)?,
                };
                if self.stopping.is_none() {
                    self.deadline = now + CONTROL_TIMEOUT;
                }
            }
            _ => return Err(format!("mensaje del propietario inválido: {line}")),
        }
        Ok(())
    }

    fn tick(&mut self, now: Instant, pipe: &mut Pipe) -> Result<(), String> {
        if self.shutdown {
            return Ok(());
        }
        let ac = self.ac.and_then(|ns| self.captured(ns));
        let sensors = self.sensors.and_then(|(ns, _)| self.captured(ns));
        if ac.is_some_and(|at| now.duration_since(at) > SAFETY_TIMEOUT)
            || sensors.is_some_and(|at| now.duration_since(at) > SAFETY_TIMEOUT)
        {
            self.stop("telemetría_de_seguridad_caducada");
        }
        let Some(coordinator) = self.coordinator.as_mut() else {
            if self.stopping.is_some() {
                self.shutdown = true;
                pipe.command("SHUTDOWN\n").map_err(debug)?;
            }
            return Ok(());
        };
        if self.stopping.is_some() && !self.draining {
            pipe.command("DRAIN\n").map_err(debug)?;
            self.draining = true;
        }
        let safe = self.stopping.is_none()
            && sensors
                .and_then(|at| now.checked_duration_since(at))
                .is_some_and(|age| age <= VRAM_TTL);
        coordinator.safety_sample(if safe { ac } else { None });

        if self.stopping.is_none() && self.pending_query.is_none() && now >= self.next_query {
            self.last_query_id += 1;
            pipe.command(&format!("QUERY_VK_BUDGET {}\n", self.last_query_id))
                .map_err(debug)?;
            self.pending_query = Some((self.last_query_id, now));
            self.next_query = now + QUERY_INTERVAL;
        }
        if safe && !self.pending_init {
            let targets = self
                .targets
                .as_ref()
                .ok_or("faltan requisitos de imágenes")?;
            if coordinator.reserve_targets(now, targets).map_err(debug)? {
                pipe.init(targets).map_err(debug)?;
                self.pending_init = true;
            }
        }
        if safe && self.initialized {
            while self.submitted + (coordinator.queued() as u64) < self.frames {
                let mut priorities = vec![Priority::P0];
                let frame_index = self.submitted + coordinator.queued() as u64;
                if frame_index.is_multiple_of(2) {
                    priorities.push(Priority::P1);
                }
                if frame_index.is_multiple_of(4) {
                    priorities.push(Priority::P2);
                }
                if !coordinator.enqueue(priorities) {
                    break;
                }
            }
        }
        for retired in coordinator
            .advance(now, self.completed, pipe)
            .map_err(debug)?
        {
            self.retired += 1;
            self.cancelled_p2 += u64::from(retired.cancelled_p2);
        }
        self.submitted = self.retired + coordinator.in_flight() as u64;
        if (self.stopping.is_some() || self.retired == self.frames) && coordinator.in_flight() == 0
        {
            coordinator.close(pipe).map_err(debug)?;
            pipe.command("SHUTDOWN\n").map_err(debug)?;
            self.shutdown = true;
        }
        Ok(())
    }
}

fn number<T: std::str::FromStr>(word: &str) -> Result<T, String> {
    word.parse()
        .map_err(|_| format!("valor de protocolo inválido: {word}"))
}

fn debug(value: impl std::fmt::Debug) -> String {
    format!("{value:?}")
}

fn run() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let owner = args
        .next()
        .ok_or("uso: vulkan-imv <owner> <frames> <argumentos del owner>")?;
    let frames = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&value| (1..=36_000).contains(&value))
        .ok_or("frames debe estar entre 1 y 36000")?;
    let start = Instant::now();
    let mut child = Command::new(owner)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(debug)?;
    let mut pipe = Pipe(child.stdin.take().expect("piped stdin"));
    let receive = read_inputs(child.stdout.take().expect("piped stdout"));
    let mut state = Run::new(start, frames);
    let result: Result<(), String> = (|| loop {
        match receive.recv_timeout(Duration::from_millis(20)) {
            Ok(Event::OwnerClosed) if state.report => break Ok(()),
            Ok(Event::OwnerClosed) => break Err("el propietario Vulkan terminó sin reporte".into()),
            Ok(Event::Owner(line)) => state.owner(Instant::now(), &line)?,
            Ok(Event::Safety(line)) => {
                if let Err(error) = state.safety(&line) {
                    state.stop(&error);
                }
            }
            Ok(Event::SafetyClosed) => state.stop("canal_de_seguridad_cerrado"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Err("canales IPC cerrados".into()),
        }
        let now = Instant::now();
        if now >= state.deadline {
            if state.stopping.is_some() || state.shutdown {
                break Err("tiempo agotado al drenar Vulkan".into());
            }
            state.stop("sin_progreso_o_sin_admisión");
        }
        state.tick(now, &mut pipe)?;
    })();
    drop(pipe);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(debug)?;
    result?;
    eprintln!(
        "frames retirados: {}, frames con P2 descartado: {}",
        state.retired, state.cancelled_p2
    );
    if let Some(reason) = state.stopping {
        return Err(format!("corte de seguridad o admisión: {reason}"));
    }
    if !status.success() {
        return Err(format!("el propietario Vulkan falló: {status}"));
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
