import hashlib

import pytest

from generate_fixture import MAX_SIZE, fixture_bytes, main


def test_empty():
    assert fixture_bytes(0) == b""


def test_wraparound():
    assert fixture_bytes(4, 254) == bytes([254, 255, 0, 1])


def test_determinism_and_limit():
    data = fixture_bytes(MAX_SIZE, 7)
    assert len(data) == MAX_SIZE
    assert data[:256] == data[-256:]
    assert data == fixture_bytes(MAX_SIZE, 7)


@pytest.mark.parametrize("size,seed", [(-1, 0), (MAX_SIZE + 1, 0), (1, -1), (1, 256)])
def test_invalid_bounds(size, seed):
    with pytest.raises(ValueError):
        fixture_bytes(size, seed)


def test_cli_output(tmp_path, capsys):
    path = tmp_path / "fixture.bin"
    assert main([str(path), "--size", "64", "--seed", "0"]) == 0
    data = bytes(range(64))
    assert path.read_bytes() == data
    assert capsys.readouterr().out.splitlines() == [
        "size_bytes: 64",
        f"sha256: {hashlib.sha256(data).hexdigest()}",
    ]


def test_no_overwrite(tmp_path):
    path = tmp_path / "fixture.bin"
    path.write_bytes(b"original")
    with pytest.raises(SystemExit) as error:
        main([str(path), "--size", "16"])
    assert error.value.code == 1
    assert path.read_bytes() == b"original"
