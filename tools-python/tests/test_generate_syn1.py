import hashlib
import struct

import pytest

from generate_syn1 import MAX_RECORDS, MAX_SIZE, build_syn1, main


def test_exact_layout():
    expected = bytes.fromhex(
        "53594e31 0100 0000 02000000 10000000 "
        "20000000 03000000 23000000 02000000 000102 0102"
    )
    assert build_syn1([3, 2]) == expected


def test_empty_container():
    assert build_syn1([]) == bytes.fromhex("53594e31 0100 0000 00000000 10000000")


def test_seed_wraparound_and_determinism():
    data = build_syn1([3, 2], 255)
    assert data[32:] == bytes([255, 0, 1, 0, 1])
    assert data == build_syn1([3, 2], 255)


def test_maximum_size():
    data = build_syn1([MAX_SIZE - 24])
    assert len(data) == MAX_SIZE
    assert struct.unpack_from("<II", data, 16) == (24, MAX_SIZE - 24)


def test_maximum_count():
    data = build_syn1([1] * MAX_RECORDS)
    assert len(data) == 16 + 9 * MAX_RECORDS
    assert struct.unpack_from("<I", data, 8) == (MAX_RECORDS,)
    assert struct.unpack_from("<II", data, 16 + 8 * (MAX_RECORDS - 1)) == (
        len(data) - 1,
        1,
    )


@pytest.mark.parametrize(
    "sizes,seed",
    [([0], 0), ([-1], 0), ([MAX_SIZE - 23], 0), ([1] * 4097, 0), ([], -1), ([], 256)],
)
def test_invalid_bounds(sizes, seed):
    with pytest.raises(ValueError):
        build_syn1(sizes, seed)


def test_cli_output(tmp_path, capsys):
    path = tmp_path / "sample.syn1"
    assert main([str(path), "--sizes", "3", "2", "--seed", "0"]) == 0
    data = build_syn1([3, 2])
    assert path.read_bytes() == data
    assert capsys.readouterr().out.splitlines() == [
        "records: 2",
        "size_bytes: 37",
        f"sha256: {hashlib.sha256(data).hexdigest()}",
    ]


def test_no_overwrite(tmp_path):
    path = tmp_path / "existing.syn1"
    path.write_bytes(b"original")
    with pytest.raises(SystemExit) as error:
        main([str(path), "--sizes", "1"])
    assert error.value.code == 1
    assert path.read_bytes() == b"original"


def test_invalid_input_does_not_create_file(tmp_path):
    path = tmp_path / "invalid.syn1"
    with pytest.raises(SystemExit) as error:
        main([str(path), "--sizes", "0"])
    assert error.value.code == 1
    assert not path.exists()
