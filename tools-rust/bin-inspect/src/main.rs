use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

const PREFIX_LIMIT: u64 = 32;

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

fn inspect(path: &Path) -> io::Result<(u64, Vec<u8>)> {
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
    let size = metadata.len();
    Ok((size, read_prefix(file)?))
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("Usage: bin-inspect <file>");
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        eprintln!("Usage: bin-inspect <file>");
        return ExitCode::from(2);
    }
    if path == "--help" || path == "-h" {
        println!("Usage: bin-inspect <file>\nRead-only size and first 32 bytes of a regular file.");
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
