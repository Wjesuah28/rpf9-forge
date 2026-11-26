use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

const PREFIX_LIMIT: u64 = 32;
const SYN1_LIMIT: u64 = 1024 * 1024;
const USAGE: &str = "Usage: bin-inspect <file>\n       bin-inspect --syn1 <file>";

fn read_prefix(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(PREFIX_LIMIT as usize);
    reader.take(PREFIX_LIMIT).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn open_regular(path: &Path) -> io::Result<(File, u64)> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok((file, metadata.len()))
}

fn inspect(path: &Path) -> io::Result<(u64, Vec<u8>)> {
    let (file, size) = open_regular(path)?;
    Ok((size, read_prefix(file)?))
}

fn inspect_syn1(path: &Path) -> io::Result<()> {
    let (file, size) = open_regular(path)?;
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "SYN1 exceeds 1 MiB limit");
    if size > SYN1_LIMIT {
        return Err(too_large());
    }
    // Also bound the actual read if the file grows after the metadata check.
    let mut data = Vec::new();
    file.take(SYN1_LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > SYN1_LIMIT {
        return Err(too_large());
    }
    let records = bin_inspect::synthetic::parse(&data)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("SYN1: {error:?}")))?;
    println!("format: SYN1");
    println!("version: 1");
    println!("size_bytes: {}", data.len());
    println!("records: {}", records.len());
    for (index, payload) in records.iter().enumerate() {
        // The parser guarantees that all payloads are slices of this buffer.
        let offset = payload.as_ptr().addr() - data.as_ptr().addr();
        println!("record[{index}]: offset={offset} size={}", payload.len());
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if path == "--syn1" {
        let Some(path) = args.next() else {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        };
        if args.next().is_some() {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        return match inspect_syn1(Path::new(&path)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("bin-inspect: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.next().is_some() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    if path == "--help" || path == "-h" {
        println!(
            "{USAGE}\nRead-only size and first 32 bytes of a regular file.\n--syn1 validates SYN1 v1 files up to 1 MiB."
        );
        return ExitCode::SUCCESS;
    }
    match inspect(Path::new(&path)) {
        Ok((size, bytes)) => {
            println!("size_bytes: {size}");
            println!("prefix_bytes: {}", bytes.len());
            println!("prefix_hex: {}", hex(&bytes));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("bin-inspect: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn empty_input() {
        assert!(read_prefix(Cursor::new([])).unwrap().is_empty());
    }

    #[test]
    fn short_input() {
        let data = [0u8, 1, 127, 255];
        assert_eq!(read_prefix(Cursor::new(data)).unwrap(), data);
    }

    #[test]
    fn bounded_read() {
        let data: Vec<u8> = (0..64).collect();
        let mut cursor = Cursor::new(data);
        assert_eq!(
            read_prefix(&mut cursor).unwrap(),
            (0..32).collect::<Vec<u8>>()
        );
        assert_eq!(cursor.position(), PREFIX_LIMIT);
    }

    #[test]
    fn hex_encoding() {
        assert_eq!(hex(&[0, 1, 127, 255]), "00 01 7f ff");
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn rejects_directory() {
        let error = inspect(&std::env::temp_dir()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
