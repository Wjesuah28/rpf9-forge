//! Boundary and corruption tests for the independent SYN1 v1 format.

use bin_inspect::ReadError;
use bin_inspect::synthetic::{ParseError, parse};

const HEADER_SIZE: usize = 16;
const RECORD_SIZE: usize = 8;
const MAX_RECORDS: usize = 4096;
const LIMIT: usize = 1024 * 1024;

fn container(entries: &[(u32, u32)], payload: &[u8]) -> Vec<u8> {
    let mut data = b"SYN1\x01\x00\x00\x00".to_vec();
    data.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_le_bytes());
    data.extend_from_slice(&16u32.to_le_bytes());
    for &(offset, length) in entries {
        data.extend_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(&length.to_le_bytes());
    }
    data.extend_from_slice(payload);
    data
}

fn set_u32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn header_mutation_matrix() {
    let original = container(&[(24, 1)], b"a");
    for (offset, value, error) in [
        (0, 0, ParseError::InvalidMagic),
        (4, 0, ParseError::UnsupportedVersion),
        (4, 255, ParseError::UnsupportedVersion),
        (5, 1, ParseError::UnsupportedVersion),
        (6, 1, ParseError::InvalidFlags),
        (7, 128, ParseError::InvalidFlags),
        (12, 0, ParseError::InvalidTableOffset),
        (12, 17, ParseError::InvalidTableOffset),
        (15, 128, ParseError::InvalidTableOffset),
    ] {
        let mut data = original.clone();
        data[offset] = value;
        assert_eq!(parse(&data), Err(error), "byte={offset}, value={value}");
    }
    for count in [4097, 65536, u32::MAX] {
        let mut data = original.clone();
        set_u32(&mut data, 8, count);
        assert_eq!(parse(&data), Err(ParseError::TooManyRecords));
    }
}

#[test]
fn every_truncated_prefix() {
    let data = container(&[(40, 1), (41, 1), (42, 1)], b"abc");
    for length in 0..data.len() {
        assert_eq!(
            parse(&data[..length]),
            Err(ParseError::Read(ReadError::OutOfBounds)),
            "length={length}"
        );
    }
    assert_eq!(parse(&data).unwrap().len(), 3);
}

#[test]
fn extreme_record_ranges() {
    for (offset, length) in [(25, 1), (24, 2), (u32::MAX, 1), (24, u32::MAX)] {
        let data = container(&[(offset, length)], b"a");
        assert!(
            matches!(
                parse(&data),
                Err(ParseError::Read(ReadError::OutOfBounds) | ParseError::SizeOverflow)
            ),
            "offset={offset}, length={length}"
        );
    }
    let data = container(&[(24, 0)], b"a");
    assert_eq!(parse(&data), Err(ParseError::EmptyRecord));
}

#[test]
fn unordered_duplicate_and_overlapping_records() {
    for entries in [
        [(34, 1), (32, 1)],
        [(32, 1), (32, 1)],
        [(32, 2), (33, 2)],
        [(31, 1), (34, 1)],
    ] {
        let data = container(&entries, b"abcde");
        assert_eq!(parse(&data), Err(ParseError::OverlappingRecord));
    }
}

#[test]
fn gaps_and_trailing_bytes_are_valid() {
    let data = container(&[(34, 2), (38, 1)], b"__ab__c__");
    let records = parse(&data).unwrap();
    assert_eq!(records, vec![&b"ab"[..], &b"c"[..]]);
    assert_eq!(records[0].as_ptr(), data[34..].as_ptr());
    assert_eq!(records[1].as_ptr(), data[38..].as_ptr());
}

#[test]
fn empty_container_with_trailing_bytes_is_valid() {
    let data = container(&[], b"unreferenced");
    assert!(parse(&data).unwrap().is_empty());
}

#[test]
fn maximum_record_count_and_truncated_table() {
    let table_end = HEADER_SIZE + RECORD_SIZE * MAX_RECORDS;
    let entries: Vec<_> = (0..MAX_RECORDS)
        .map(|index| (u32::try_from(table_end + index).unwrap(), 1))
        .collect();
    let data = container(&entries, &[0x5a; MAX_RECORDS]);
    let records = parse(&data).unwrap();
    assert_eq!(records.len(), MAX_RECORDS);
    for (index, payload) in records.iter().enumerate() {
        assert_eq!(*payload, &[0x5a]);
        assert_eq!(payload.as_ptr(), data[table_end + index..].as_ptr());
    }
    assert_eq!(
        parse(&data[..table_end - 1]),
        Err(ParseError::Read(ReadError::OutOfBounds))
    );
}

#[test]
fn exact_one_mib_container_and_missing_last_byte() {
    let payload = vec![0x5a; LIMIT - HEADER_SIZE - RECORD_SIZE];
    let data = container(&[(24, u32::try_from(payload.len()).unwrap())], &payload);
    assert_eq!(data.len(), LIMIT);
    assert_eq!(parse(&data).unwrap(), vec![payload.as_slice()]);
    assert_eq!(
        parse(&data[..LIMIT - 1]),
        Err(ParseError::Read(ReadError::OutOfBounds))
    );
}
