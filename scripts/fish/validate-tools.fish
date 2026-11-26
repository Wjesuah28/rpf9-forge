#!/usr/bin/env fish

function check_interop --argument-names root tmp
    set -l py "$root/tools-python/.venv/bin/python"
    set -l manifest "$root/tools-rust/bin-inspect/Cargo.toml"
    set -l hash fdeab9acf3710362bd2658cdc9a29e8f9c757fcf9811603a8c447cd1d9151108
    set -l prefix '00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f'

    "$py" "$root/tools-python/generate_fixture.py" "$tmp/sample.bin" --size 64 --seed 0 > "$tmp/python.txt"
    or return 1
    cargo run --manifest-path "$manifest" --locked --release --quiet -- "$tmp/sample.bin" > "$tmp/rust.txt"
    or return 1

    printf '%s\n' 'size_bytes: 64' "sha256: $hash" | diff - "$tmp/python.txt"
    or return 1
    printf '%s\n' 'size_bytes: 64' 'prefix_bytes: 32' "prefix_hex: $prefix" | diff - "$tmp/rust.txt"
    or return 1
    printf '%s  %s\n' "$hash" "$tmp/sample.bin" | sha256sum --check
    or return 1
    echo INTEROPERABILITY_PASS
end

function check_syn1_interop --argument-names root tmp
    set -l py "$root/tools-python/.venv/bin/python"
    set -l manifest "$root/tools-rust/bin-inspect/Cargo.toml"
    set -l hash dd5dbcf9922b4ea652d4ea62e2a3c562de27b3730e78fb018adbfb5289fe2009

    "$py" "$root/tools-python/generate_syn1.py" "$tmp/sample.syn1" --sizes 3 2 --seed 0 > "$tmp/syn1-python.txt"
    or return 1
    cargo run --manifest-path "$manifest" --locked --release --quiet -- --syn1 "$tmp/sample.syn1" > "$tmp/syn1-rust.txt"
    or return 1

    printf '%s\n' 'records: 2' 'size_bytes: 37' "sha256: $hash" | diff - "$tmp/syn1-python.txt"
    or return 1
    printf '%s\n' 'format: SYN1' 'version: 1' 'size_bytes: 37' 'records: 2' 'record[0]: offset=32 size=3' 'record[1]: offset=35 size=2' | diff - "$tmp/syn1-rust.txt"
    or return 1
    printf '%s  %s\n' "$hash" "$tmp/sample.syn1" | sha256sum --check
    or return 1
    echo SYN1_INTEROPERABILITY_PASS
end

function validate_tools --argument-names root
    set -l py_dir "$root/tools-python"
    set -l py "$py_dir/.venv/bin/python"
    set -l ruff "$py_dir/.venv/bin/ruff"

    if not test -x "$py"; or not test -x "$ruff"
        echo 'Missing Python development environment. Install requirements-dev.txt in tools-python/.venv.' >&2
        return 1
    end

    cd "$root/tools-rust/bin-inspect"; or return 1
    echo '=== Rust ==='
    cargo fmt --check; or return 1
    cargo clippy --locked --all-targets -- -D warnings; or return 1
    cargo test --locked; or return 1
    cargo build --locked --release; or return 1

    cd "$py_dir"; or return 1
    echo '=== Python ==='
    "$ruff" check .; or return 1
    "$py" -m pytest -q; or return 1

    echo '=== Python / Rust ==='
    set -l tmp (mktemp -d)
    test -n "$tmp"; and test -d "$tmp"; or return 1
    check_interop "$root" "$tmp"
    and check_syn1_interop "$root" "$tmp"
    set -l rc $status
    rm -f -- "$tmp/sample.bin" "$tmp/python.txt" "$tmp/rust.txt" \
        "$tmp/sample.syn1" "$tmp/syn1-python.txt" "$tmp/syn1-rust.txt"
    or return 1
    rmdir -- "$tmp"; or return 1
    test "$rc" -eq 0; or return "$rc"
    echo VALIDATE_TOOLS_PASS
end

set -l script_dir (dirname -- (status filename))
set -l root (realpath -- "$script_dir/../..")
test -n "$root"; and test -d "$root"; or exit 1
validate_tools "$root"
exit $status
