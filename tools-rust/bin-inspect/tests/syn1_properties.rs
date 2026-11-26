//! Deterministic property checks for the independent SYN1 format.

use bin_inspect::synthetic::parse;
use std::ops::Range;

struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        self.next() as usize % limit
    }

    fn bytes(&mut self, count: usize) -> Vec<u8> {
        (0..count).map(|_| self.next() as u8).collect()
    }
}

// Independent reference: direct indexing after bounds checks and u64 arithmetic.
fn word(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u64::from(u32::from_le_bytes(bytes.try_into().ok()?)))
}

fn reference(data: &[u8]) -> Option<Vec<Range<usize>>> {
    if data.get(..8)? != b"SYN1\x01\x00\x00\x00" {
        return None;
    }
    let count = word(data, 8)?;
    if count > 4096 || word(data, 12)? != 16 {
        return None;
    }
    let mut end = 16 + 8 * count;
    let size = u64::try_from(data.len()).ok()?;
    if end > size {
        return None;
    }
    let mut ranges = Vec::new();
    for index in 0..usize::try_from(count).ok()? {
        let offset = word(data, 16 + 8 * index)?;
        let length = word(data, 20 + 8 * index)?;
        if length == 0 || offset < end || offset + length > size {
            return None;
        }
        end = offset + length;
        ranges.push(usize::try_from(offset).ok()?..usize::try_from(end).ok()?);
    }
    Some(ranges)
}

fn compare(data: &[u8], case: usize) {
    match (reference(data), parse(data)) {
        (None, Err(_)) => {}
        (Some(ranges), Ok(records)) => {
            assert_eq!(records.len(), ranges.len(), "case={case}");
            for (record, range) in records.iter().zip(ranges) {
                let expected = &data[range];
                assert_eq!(*record, expected, "case={case}");
                assert_eq!(record.as_ptr(), expected.as_ptr(), "case={case}");
            }
        }
        (expected, actual) => panic!("case={case}: reference={expected:?}, parser={actual:?}"),
    }
}

fn valid_container(rng: &mut Rng) -> (Vec<u8>, Vec<Range<usize>>) {
    let count = rng.below(17);
    let mut data = b"SYN1\x01\x00\x00\x00".to_vec();
    data.extend_from_slice(&(count as u32).to_le_bytes());
    data.extend_from_slice(&16u32.to_le_bytes());
    data.resize(16 + count * 8, 0);
    let mut ranges = Vec::new();
    for index in 0..count {
        let gap = rng.below(8);
        data.extend(rng.bytes(gap));
        let start = data.len();
        let length = 1 + rng.below(64);
        data.extend(rng.bytes(length));
        let entry = 16 + 8 * index;
        data[entry..entry + 4].copy_from_slice(&(start as u32).to_le_bytes());
        data[entry + 4..entry + 8].copy_from_slice(&(length as u32).to_le_bytes());
        ranges.push(start..data.len());
    }
    let trailing = rng.below(8);
    data.extend(rng.bytes(trailing));
    (data, ranges)
}

#[test]
fn random_buffers_match_reference() {
    let mut rng = Rng(0x1020_3040);
    for case in 0..4096 {
        let length = rng.below(513);
        let mut data = rng.bytes(length);
        // Some inputs deliberately reach past the magic/version checks.
        if length >= 16 && (case & 3) != 0 {
            data[..8].copy_from_slice(b"SYN1\x01\x00\x00\x00");
            data[12..16].copy_from_slice(&16u32.to_le_bytes());
            if (case & 3) != 1 {
                let count = rng.below(65) as u32;
                data[8..12].copy_from_slice(&count.to_le_bytes());
            }
        }
        compare(&data, case);
    }
}

#[test]
fn generated_containers_preserve_payloads() {
    let mut rng = Rng(0x5060_7080);
    for case in 0..512 {
        let (data, ranges) = valid_container(&mut rng);
        assert_eq!(reference(&data), Some(ranges.clone()), "case={case}");
        let records = parse(&data).unwrap();
        assert_eq!(records.len(), ranges.len(), "case={case}");
        for (record, range) in records.iter().zip(ranges) {
            assert_eq!(*record, &data[range], "case={case}");
        }
        compare(&data, case);
    }
}

#[test]
fn mutated_containers_match_reference() {
    let mut rng = Rng(0x90a0_b0c0);
    for case in 0..4096 {
        let (mut data, _) = valid_container(&mut rng);
        match case % 4 {
            0 => {
                let index = rng.below(data.len());
                data[index] ^= 1 << rng.below(8);
            }
            1 => {
                let length = rng.below(data.len());
                data.truncate(length);
            }
            2 => {
                let offset = rng.below(data.len() - 3);
                data[offset..offset + 4].copy_from_slice(&rng.next().to_le_bytes());
            }
            _ => {
                let extra = rng.below(33);
                data.extend(rng.bytes(extra));
            }
        }
        compare(&data, case);
    }
}
