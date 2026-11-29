#![forbid(unsafe_code)]
use memory_pool::Fit;
use pool_vulkan_adapter::{Adapter, Class, Config, Preference, Requirements};
use std::{fs, io};

fn rss() -> io::Result<u64> {
    let text = fs::read_to_string("/proc/self/smaps_rollup")?;
    text.lines()
        .find_map(|l| l.strip_prefix("Rss:"))
        .and_then(|s| s.split_ascii_whitespace().next())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("Rss missing"))
}
fn sample(label: &str) {
    match rss() {
        Ok(n) => println!("{label}_rss_kib={n}"),
        Err(e) => println!("{label}_rss_unavailable={e}"),
    }
}
fn main() {
    const N: usize = 32_768;
    let mut a = Adapter::new(Config {
        fit: Fit::First,
        parent_size: 4096,
        max_parents: 1024,
        max_dedicated_bytes: 0,
        max_records: N,
        queues: 2,
        memory_type: 0,
        heap: 0,
        granularity: 64,
        preference: Preference::UsePool,
    })
    .unwrap();
    sample("baseline");
    for i in 1..=N {
        a.allocate(Requirements {
            nominal: 19,
            physical: 32,
            alignment: 32,
            memory_type_bits: 1,
            memory_type: 0,
            heap: 0,
            class: Class::Buffer,
            requires_dedicated: false,
            prefers_dedicated: false,
            resource: i as u64,
            owner: 1,
        })
        .unwrap();
    }
    sample("live");
    println!("{:?}", a.metadata());
    a.verify().unwrap();
    drop(a);
    sample("after_drop");
}
