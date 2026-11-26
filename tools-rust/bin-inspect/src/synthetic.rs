//! Parser for the independently specified SYN1 test container.

use crate::{Endian, ReadError, Reader};

const HEADER_SIZE: usize = 16;
const RECORD_SIZE: usize = 8;
const MAX_RECORDS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    Read(ReadError),
    InvalidMagic,
    UnsupportedVersion,
    InvalidFlags,
    InvalidTableOffset,
    TooManyRecords,
    SizeOverflow,
    EmptyRecord,
    OverlappingRecord,
}

impl From<ReadError> for ParseError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

/// Validates the entire table and borrows each payload without copying it.
/// Records must be nonempty, ordered and nonoverlapping.
pub fn parse(data: &[u8]) -> Result<Vec<&[u8]>, ParseError> {
    let mut reader = Reader::new(data);
    if reader.read_bytes(4)? != b"SYN1" {
        return Err(ParseError::InvalidMagic);
    }
    if reader.read_u16(Endian::Little)? != 1 {
        return Err(ParseError::UnsupportedVersion);
    }
    if reader.read_u16(Endian::Little)? != 0 {
        return Err(ParseError::InvalidFlags);
    }
    let count = to_usize(reader.read_u32(Endian::Little)?)?;
    if count > MAX_RECORDS {
        return Err(ParseError::TooManyRecords);
    }
    let table_offset = to_usize(reader.read_u32(Endian::Little)?)?;
    if table_offset != HEADER_SIZE {
        return Err(ParseError::InvalidTableOffset);
    }
    let table_size = count
        .checked_mul(RECORD_SIZE)
        .ok_or(ParseError::SizeOverflow)?;
    let table_end = table_offset
        .checked_add(table_size)
        .ok_or(ParseError::SizeOverflow)?;
    reader.read_at(table_offset, table_size)?;
    reader.seek(table_offset)?;

    let mut records = Vec::with_capacity(count);
    let mut previous_end = table_end;
    for _ in 0..count {
        let offset = to_usize(reader.read_u32(Endian::Little)?)?;
        let length = to_usize(reader.read_u32(Endian::Little)?)?;
        if length == 0 {
            return Err(ParseError::EmptyRecord);
        }
        if offset < previous_end {
            return Err(ParseError::OverlappingRecord);
        }
        let end = offset.checked_add(length).ok_or(ParseError::SizeOverflow)?;
        let payload = reader.read_at(offset, length)?;
        records.push(payload);
        previous_end = end;
    }
    Ok(records)
}

fn to_usize(value: u32) -> Result<usize, ParseError> {
    usize::try_from(value).map_err(|_| ParseError::SizeOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let mut data = b"SYN1".to_vec();
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        for value in [2u32, 16, 32, 3, 35, 2] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        data.extend_from_slice(b"abcde");
        data
    }

    fn set_u32(data: &mut [u8], offset: usize, value: u32) {
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn valid_records() {
        let data = fixture();
        let records = parse(&data).unwrap();
        assert_eq!(records, vec![&b"abc"[..], &b"de"[..]]);
        assert_eq!(records[0].as_ptr(), data[32..].as_ptr());
    }

    #[test]
    fn empty_container() {
        let mut data = fixture();
        set_u32(&mut data, 8, 0);
        data.truncate(HEADER_SIZE);
        assert!(parse(&data).unwrap().is_empty());
    }

    #[test]
    fn rejects_all_truncated_prefixes() {
        let data = fixture();
        for length in 0..data.len() {
            assert!(parse(&data[..length]).is_err(), "length={length}");
        }
    }

    #[test]
    fn invalid_magic() {
        let mut data = fixture();
        data[0] = 0;
        assert_eq!(parse(&data), Err(ParseError::InvalidMagic));
    }

    #[test]
    fn unsupported_version() {
        let mut data = fixture();
        data[4] = 2;
        assert_eq!(parse(&data), Err(ParseError::UnsupportedVersion));
    }

    #[test]
    fn invalid_flags() {
        let mut data = fixture();
        data[6] = 1;
        assert_eq!(parse(&data), Err(ParseError::InvalidFlags));
    }

    #[test]
    fn invalid_table_offset() {
        let mut data = fixture();
        set_u32(&mut data, 12, 15);
        assert_eq!(parse(&data), Err(ParseError::InvalidTableOffset));
    }

    #[test]
    fn excessive_count() {
        let mut data = fixture();
        for count in [4097, u32::MAX] {
            set_u32(&mut data, 8, count);
            assert_eq!(parse(&data), Err(ParseError::TooManyRecords));
        }
    }

    #[test]
    fn record_overlaps_table() {
        let mut data = fixture();
        set_u32(&mut data, 16, 31);
        assert_eq!(parse(&data), Err(ParseError::OverlappingRecord));
    }

    #[test]
    fn overlapping_records() {
        let mut data = fixture();
        set_u32(&mut data, 24, 34);
        assert_eq!(parse(&data), Err(ParseError::OverlappingRecord));
    }

    #[test]
    fn empty_record() {
        let mut data = fixture();
        set_u32(&mut data, 20, 0);
        assert_eq!(parse(&data), Err(ParseError::EmptyRecord));
    }

    #[test]
    fn out_of_bounds_record() {
        let mut data = fixture();
        set_u32(&mut data, 28, 3);
        assert_eq!(parse(&data), Err(ParseError::Read(ReadError::OutOfBounds)));
        set_u32(&mut data, 24, u32::MAX);
        assert!(parse(&data).is_err());
    }
}
