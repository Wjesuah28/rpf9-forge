import importlib.util
from pathlib import Path

import pytest

spec = importlib.util.spec_from_file_location(
    "pressure", Path(__file__).with_name("run-pressure.py")
)
p = importlib.util.module_from_spec(spec)
spec.loader.exec_module(p)


def test_plan_and_pending_only_at_plateau():
    phases = p.sequence(False)
    assert len(phases) == 47
    assert phases[22:25] == ["plateau"] * 3
    rows = [
        {
            "phase": phase,
            "budget_bytes": 5755 * p.MIB + 7,
            "usage_bytes": 1,
            "global_bytes": p.MIB + 1,
        }
        for phase in phases
    ]
    real, simulated = p.inputs(rows, False), p.inputs(rows, True)
    assert real == [(5755, 1, 2, 0)] * 47
    assert [r[:3] for r in simulated] == [r[:3] for r in real]
    assert [r[3] for r in simulated] == [0] * 22 + [1024] * 3 + [0] * 22


def test_hysteresis_and_decision_edges():
    margins = [
        384,
        383,
        384,
        384,
        384,
        1024,
        1024,
        1024,
        929,
        928,
        800,
        256,
        128,
        127,
        1023,
        1023,
        1023,
        1024,
        1024,
        1024,
    ]
    result = list(p.reference((6144, 0, 4800 - m, 0) for m in margins))
    assert [r["pressure"] for r in result] == (
        ["Critical"] * 4
        + ["Elevated"] * 3
        + ["Normal"] * 3
        + ["Elevated"]
        + ["Critical"] * 5
        + ["Elevated"] * 3
        + ["Normal"]
    )
    assert [r["optional_128"] for r in result[8:10]] == ["true", "false"]
    assert [r["required_128"] for r in result[12:14]] == ["true", "false"]


def pilot_fixture():
    rows = []
    for i, phase in enumerate(p.sequence(True)):
        occupied = i == 1
        rows.append(
            {
                "sample": i,
                "phase": phase,
                "start_ns": i * 10 + 1,
                "end_ns": i * 10 + 2,
                "blocks": int(occupied),
                "live_bytes": p.BLOCK * occupied,
                "changed_bytes": p.BLOCK * (i > 0),
                "heap": 0,
                "memory_type": 1 if i else -1,
                "type_flags": int(i > 0),
                "budget_bytes": 5600 * p.MIB,
                "usage_bytes": p.BLOCK * occupied,
                "global_bytes": 50 * p.MIB + p.BLOCK * occupied,
                "free_bytes": 0,
                "reserved_bytes": 0,
                "temperature_c": 50,
                "ac_online": 1,
                "allocated": int(i > 0),
                "freed": int(i == 2),
            }
        )
    return rows


@pytest.mark.parametrize(
    "key,value",
    [
        ("ac_online", 0),
        ("temperature_c", 85),
        ("start_ns", 1),
        ("end_ns", p.FRESH_NS + 15),
        ("budget_bytes", 0),
        ("usage_bytes", -1),
        ("live_bytes", 0),
        ("type_flags", 0),
        ("allocated", 2),
    ],
)
def test_reject_bad_measurement(key, value):
    rows = pilot_fixture()
    rows[1][key] = value
    with pytest.raises(ValueError):
        p.audit_trace(rows, p.sequence(True))


def test_guard_and_actual_requirement():
    rows = p.audit_trace(pilot_fixture(), p.sequence(True))
    guard = (
        f"5 GUARD start=4 bytes={p.BLOCK} heap=0 type=1 flags=1 budget={5600 * p.MIB} "
        f"usage=0 global={4544 * p.MIB} temp=49 ac=1 live=0\n"
        "30 CLEANUP allocated=1 freed=1 live=0\n"
    )
    assert len(p.audit_guards(guard, rows)) == 1
    for invalid in (
        guard.replace(f"global={4544 * p.MIB}", f"global={4544 * p.MIB + 1}"),
        guard.replace(f"bytes={p.BLOCK}", f"bytes={p.BLOCK + 1}"),
        guard.replace("freed=1", "freed=0"),
    ):
        with pytest.raises(ValueError):
            p.audit_guards(invalid, rows)
