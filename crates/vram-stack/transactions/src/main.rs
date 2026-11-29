#![forbid(unsafe_code)]
mod ipc;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use vram_transactions::{BLOCK, Coordinator, Result, ensure, stamp};

fn pilot(c: &mut Coordinator<ipc::Owner>, workers: u64) -> Result<()> {
    let mut requirements = Vec::new();
    for id in 1..=workers {
        requirements.push((id, c.prepare(id)?));
    }
    c.sample()?;
    let barrier = Barrier::new(workers as usize);
    let desk = &c.desk;
    let outcomes = thread::scope(|s| {
        let handles: Vec<_> = requirements
            .into_iter()
            .map(|(id, size)| {
                let b = &barrier;
                s.spawn(move || {
                    b.wait();
                    desk.admit(id, size)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| "worker panic".to_owned())
                    .and_then(|x| x)
            })
            .collect::<Vec<_>>()
    });
    for result in outcomes {
        result?;
    }
    for id in 1..=workers {
        c.allocate(id)?;
    }
    c.sample()?;
    let (pending, confirmed, admitted, rejected) = c.desk.counts()?;
    ensure(
        (pending, confirmed, admitted, rejected) == (0, workers * BLOCK, workers, 0),
        "plateau mismatch",
    )?;
    println!(
        "{} event=PLATEAU physical={confirmed} confirmed={confirmed} resources={workers}",
        stamp()
    );
    for id in (1..=workers).rev() {
        c.release(id)?;
    }
    c.sample()?;
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure(
        args.len() == 4,
        "usage: vram-transactions owner new-result-dir 1|2|4",
    )?;
    let workers = args[3].parse::<u64>().map_err(|e| e.to_string())?;
    ensure([1, 2, 4].contains(&workers), "invalid worker cap")?;
    let folder = Path::new(&args[2]);
    std::fs::create_dir(folder).map_err(|e| e.to_string())?;
    let owner = ipc::Owner::start(Path::new(&args[1]), folder, workers)?;
    let mut coord = Coordinator::new(owner, workers)?;
    let run = pilot(&mut coord, workers);
    let close = coord.close();
    if run.is_err() || close.is_err() {
        return Err(format!("pilot={run:?} cleanup={close:?}"));
    }
    println!("{} event=PASS workers={workers}", stamp());
    Ok(())
}
