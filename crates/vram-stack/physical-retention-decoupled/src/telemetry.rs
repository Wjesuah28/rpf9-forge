use physical_pools::{Result, err, require};
use std::time::{Duration, Instant};

pub const TTL_NS: u64 = 500_000_000;
pub const TTL: Duration = Duration::from_nanos(TTL_NS);
pub const AC_POWER: u64 = 1;
pub const NVML_TEMP: u64 = 2;
pub const NVML_MEMORY: u64 = 3;
pub const VULKAN_BUDGET: u64 = 4;
pub const TELEMETRY_PUBLICATION: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub verb: char,
    pub token: String,
    pub generation: u64,
    pub seq: u64,
    pub source: u64,
    pub begin: u64,
    pub end: u64,
    pub state: u64,
    pub code: i64,
    pub errno: u64,
    pub values: [u64; 3],
    pub complete: u64,
}
impl Packet {
    pub fn request(token: &str, generation: u64, seq: u64, source: u64, begin: u64) -> Self {
        Self {
            verb: 'Q',
            token: token.into(),
            generation,
            seq,
            source,
            begin,
            end: 0,
            state: 0,
            code: 0,
            errno: 0,
            values: [0; 3],
            complete: 0,
        }
    }
    pub fn wire(&self) -> String {
        let Self {
            verb,
            token,
            generation,
            seq,
            source,
            begin,
            end,
            state,
            code,
            errno,
            values,
            complete,
        } = self;
        format!(
            "TEL1 {verb} {token} {generation} {seq} {source} {begin} {end} {state} {code} {errno} {} {} {} {complete}\n",
            values[0], values[1], values[2]
        )
    }
    pub fn parse(line: &str) -> Result<Self> {
        let parts: Vec<_> = line.split_ascii_whitespace().collect();
        let [
            "TEL1",
            verb,
            token,
            generation,
            seq,
            source,
            begin,
            end,
            state,
            code,
            errno,
            a,
            b,
            c,
            complete,
        ] = parts.as_slice()
        else {
            return Err("malformed telemetry envelope".into());
        };
        require(
            token.len() == 32
                && token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "bad telemetry identity",
        )?;
        let number = |s: &str| s.parse::<u64>().map_err(err);
        let output = Self {
            verb: match *verb {
                "Q" => 'Q',
                "R" => 'R',
                "E" => 'E',
                "A" => 'A',
                _ => return Err("unknown telemetry verb".into()),
            },
            token: (*token).into(),
            generation: number(generation)?,
            seq: number(seq)?,
            source: number(source)?,
            begin: number(begin)?,
            end: number(end)?,
            state: number(state)?,
            code: code.parse().map_err(err)?,
            errno: number(errno)?,
            values: [number(a)?, number(b)?, number(c)?],
            complete: number(complete)?,
        };
        require(
            output.wire() == line,
            "noncanonical or incomplete telemetry frame",
        )?;
        Ok(output)
    }
    pub fn same_request(&self, q: &Self, kind: char) -> bool {
        self.verb == kind
            && self.token == q.token
            && self.generation == q.generation
            && self.seq == q.seq
            && self.source == q.source
    }
    pub fn valid_window(&self, minimum: u64, now: u64) -> bool {
        self.complete == 1
            && self.begin >= minimum
            && self.begin <= self.end
            && self.end <= now
            && self.end - self.begin <= TTL_NS
            && now - self.begin <= TTL_NS
    }
    pub fn online(&self) -> bool {
        self.state == 1 && self.code == 2 && self.errno == 0 && self.values == [0x310a, 0, 0]
    }
}
pub struct Anchor {
    native: u64,
    earliest: Instant,
    latest: Instant,
}
impl Anchor {
    pub fn new(native: u64, earliest: Instant, latest: Instant) -> Self {
        Self {
            native,
            earliest,
            latest,
        }
    }
    fn estimate(&self, since: Instant) -> Result<u64> {
        let elapsed = u64::try_from(since.elapsed().as_nanos()).map_err(err)?;
        self.native
            .checked_add(elapsed)
            .ok_or_else(|| "monotonic counter overflow".into())
    }
    pub fn lower(&self) -> Result<u64> {
        self.estimate(self.latest)
    }
    pub fn upper(&self) -> Result<u64> {
        self.estimate(self.earliest)
    }
}
