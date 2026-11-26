use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn new() -> Self {
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bin-inspect-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create fixture directory: {error}"),
            }
        }
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_bin-inspect"))
}

fn stdout(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn empty_file() {
    let dir = FixtureDir::new();
    let path = dir.0.join("empty.bin");
    fs::write(&path, []).unwrap();
    let output = cli().arg(&path).output().unwrap();
    assert_eq!(
        stdout(&output),
        "size_bytes: 0\nprefix_bytes: 0\nprefix_hex: \n"
    );
}

#[test]
fn bounded_prefix_and_read_only() {
    let dir = FixtureDir::new();
    let path = dir.0.join("fixture with spaces.bin");
    let data: Vec<u8> = (0..=255).collect();
    fs::write(&path, &data).unwrap();
    let output = cli().arg(&path).output().unwrap();
    assert_eq!(
        stdout(&output),
        concat!(
            "size_bytes: 256\nprefix_bytes: 32\nprefix_hex: ",
            "00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f ",
            "10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f\n"
        )
    );
    assert_eq!(fs::read(&path).unwrap(), data);
}

#[test]
fn missing_file_fails() {
    let dir = FixtureDir::new();
    let output = cli().arg(dir.0.join("missing.bin")).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("bin-inspect:"));
}

#[test]
fn directory_fails() {
    let dir = FixtureDir::new();
    let output = cli().arg(&dir.0).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("expected a regular file"));
}

#[test]
fn invalid_arguments_fail() {
    for output in [
        cli().output().unwrap(),
        cli().args(["one", "two"]).output().unwrap(),
    ] {
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: bin-inspect"));
    }
}

#[test]
fn help_succeeds() {
    for flag in ["--help", "-h"] {
        let output = cli().arg(flag).output().unwrap();
        assert!(stdout(&output).starts_with("Usage: bin-inspect"));
    }
}
