"""Generate deterministic containers of the independent SYN1 test format."""

import argparse
import hashlib
import struct
from pathlib import Path

from generate_fixture import MAX_SIZE, fixture_bytes

HEADER_SIZE = 16
RECORD_SIZE = 8
MAX_RECORDS = 4096


def build_syn1(sizes: list[int], seed: int = 0) -> bytes:
    """Return a packed SYN1 v1 container, at most 1 MiB including metadata."""
    if not 0 <= seed <= 255:
        raise ValueError("seed must be between 0 and 255")
    count = len(sizes)
    if count > MAX_RECORDS:
        raise ValueError(f"at most {MAX_RECORDS} records are allowed")
    if any(size <= 0 for size in sizes):
        raise ValueError("record sizes must be positive")

    offset = HEADER_SIZE + RECORD_SIZE * count
    if offset + sum(sizes) > MAX_SIZE:
        raise ValueError(f"container must not exceed {MAX_SIZE} bytes")

    data = bytearray(struct.pack("<4sHHII", b"SYN1", 1, 0, count, HEADER_SIZE))
    for size in sizes:
        data.extend(struct.pack("<II", offset, size))
        offset += size
    for index, size in enumerate(sizes):
        data.extend(fixture_bytes(size, (seed + index) % 256))
    return bytes(data)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--sizes", nargs="*", type=int, required=True)
    parser.add_argument("--seed", type=int, default=0)
    args = parser.parse_args(argv)
    try:
        data = build_syn1(args.sizes, args.seed)
        with args.output.open("xb") as file:
            file.write(data)
    except (OSError, ValueError) as error:
        parser.exit(1, f"generate_syn1: {error}\n")
    print(f"records: {len(args.sizes)}")
    print(f"size_bytes: {len(data)}")
    print(f"sha256: {hashlib.sha256(data).hexdigest()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
