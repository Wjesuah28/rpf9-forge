//! Bounded, read-only access to independent binary fixtures.

pub mod synthetic;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    OffsetOverflow,
    OutOfBounds,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OffsetOverflow => f.write_str("offset plus length overflows"),
            Self::OutOfBounds => f.write_str("read or seek outside input"),
        }
    }
}

impl std::error::Error for ReadError {}

#[derive(Debug, Clone, Copy)]
pub enum Endian {
    Little,
    Big,
}

/// Borrows an existing buffer; never allocates or modifies its contents.
/// Failed reads and seeks leave the cursor unchanged.
#[derive(Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.position
    }

    pub fn seek(&mut self, offset: usize) -> Result<(), ReadError> {
        if offset > self.data.len() {
            return Err(ReadError::OutOfBounds);
        }
        self.position = offset;
        Ok(())
    }

    /// Reads a range without moving the cursor.
    pub fn read_at(&self, offset: usize, length: usize) -> Result<&'a [u8], ReadError> {
        let end = offset
            .checked_add(length)
            .ok_or(ReadError::OffsetOverflow)?;
        self.data.get(offset..end).ok_or(ReadError::OutOfBounds)
    }

    pub fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], ReadError> {
        let bytes = self.read_at(self.position, length)?;
        self.position += length;
        Ok(bytes)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], ReadError> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(self.read_bytes(N)?);
        Ok(bytes)
    }

    pub fn read_u8(&mut self) -> Result<u8, ReadError> {
        Ok(u8::from_ne_bytes(self.read_array()?))
    }

    pub fn read_u16(&mut self, endian: Endian) -> Result<u16, ReadError> {
        let bytes = self.read_array()?;
        Ok(match endian {
            Endian::Little => u16::from_le_bytes(bytes),
            Endian::Big => u16::from_be_bytes(bytes),
        })
    }

    pub fn read_u32(&mut self, endian: Endian) -> Result<u32, ReadError> {
        let bytes = self.read_array()?;
        Ok(match endian {
            Endian::Little => u32::from_le_bytes(bytes),
            Endian::Big => u32::from_be_bytes(bytes),
        })
    }

    pub fn read_u64(&mut self, endian: Endian) -> Result<u64, ReadError> {
        let bytes = self.read_array()?;
        Ok(match endian {
            Endian::Little => u64::from_le_bytes(bytes),
            Endian::Big => u64::from_be_bytes(bytes),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input() {
        let mut reader = Reader::new(&[]);
        assert_eq!(reader.remaining(), 0);
        assert_eq!(reader.read_bytes(0), Ok(&[][..]));
        assert_eq!(reader.read_u8(), Err(ReadError::OutOfBounds));
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn sequential_reads() {
        let mut reader = Reader::new(&[1, 2, 3, 4]);
        assert_eq!(reader.read_u8(), Ok(1));
        assert_eq!(reader.read_bytes(2), Ok(&[2, 3][..]));
        assert_eq!(reader.position(), 3);
        assert_eq!(reader.remaining(), 1);
        assert_eq!(reader.read_u8(), Ok(4));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn little_endian() {
        let mut reader = Reader::new(&[1, 2, 1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(reader.read_u16(Endian::Little), Ok(0x0201));
        assert_eq!(reader.read_u32(Endian::Little), Ok(0x04030201));
        assert_eq!(reader.read_u64(Endian::Little), Ok(0x0807060504030201));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn big_endian() {
        let mut reader = Reader::new(&[1, 2, 1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(reader.read_u16(Endian::Big), Ok(0x0102));
        assert_eq!(reader.read_u32(Endian::Big), Ok(0x01020304));
        assert_eq!(reader.read_u64(Endian::Big), Ok(0x0102030405060708));
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn truncated_reads_preserve_position() {
        let mut reader = Reader::new(&[1, 2, 3]);
        assert_eq!(reader.read_u8(), Ok(1));
        assert_eq!(reader.read_u64(Endian::Little), Err(ReadError::OutOfBounds));
        assert_eq!(reader.read_u32(Endian::Big), Err(ReadError::OutOfBounds));
        assert_eq!(reader.position(), 1);
        assert_eq!(reader.read_u16(Endian::Big), Ok(0x0203));
        assert_eq!(reader.read_u16(Endian::Big), Err(ReadError::OutOfBounds));
        assert_eq!(reader.position(), 3);
    }

    #[test]
    fn seek_boundaries() {
        let mut reader = Reader::new(&[1, 2]);
        assert_eq!(reader.seek(2), Ok(()));
        assert_eq!(reader.seek(3), Err(ReadError::OutOfBounds));
        assert_eq!(reader.position(), 2);
        assert_eq!(reader.seek(0), Ok(()));
        assert_eq!(reader.read_u8(), Ok(1));
    }

    #[test]
    fn random_access_preserves_position() {
        let mut reader = Reader::new(&[1, 2, 3, 4]);
        assert_eq!(reader.seek(1), Ok(()));
        assert_eq!(reader.read_at(2, 2), Ok(&[3, 4][..]));
        assert_eq!(reader.read_at(4, 0), Ok(&[][..]));
        assert_eq!(reader.read_at(4, 1), Err(ReadError::OutOfBounds));
        assert_eq!(reader.read_at(5, 0), Err(ReadError::OutOfBounds));
        assert_eq!(reader.position(), 1);
    }

    #[test]
    fn offset_overflow() {
        let mut reader = Reader::new(&[1, 2]);
        assert_eq!(reader.seek(1), Ok(()));
        assert_eq!(
            reader.read_at(usize::MAX, 1),
            Err(ReadError::OffsetOverflow)
        );
        assert_eq!(
            reader.read_bytes(usize::MAX),
            Err(ReadError::OffsetOverflow)
        );
        assert_eq!(reader.position(), 1);
        assert_eq!(reader.read_u8(), Ok(2));
    }
}
