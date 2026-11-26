"""Generate small, deterministic binary fixtures for independent CLI tests."""

import argparse
import hashlib
from pathlib import Path

MAX_SIZE = 1024 * 1024


def fixture_bytes(size: int, seed: int = 0) -> bytes:
    """Return a repeating byte sequence starting at seed."""
    if not 0 <= size <= MAX_SIZE:
        raise ValueError(f"size must be between 0 and {MAX_SIZE}")
    if not 0 <= seed <= 255:
        raise ValueError("seed must be between 0 and 255")
    block = bytes((seed + i) % 256 for i in range(256))
    return (block * ((size + 255) // 256))[:size]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--size", type=int, required=True)
    parser.add_argument("--seed", type=int, default=0)
    args = parser.parse_args(argv)
    try:
        data = fixture_bytes(args.size, args.seed)
        with args.output.open("xb") as file:
            file.write(data)
    except (OSError, ValueError) as error:
        parser.exit(1, f"generate_fixture: {error}\n")
    print(f"size_bytes: {len(data)}")
    print(f"sha256: {hashlib.sha256(data).hexdigest()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
