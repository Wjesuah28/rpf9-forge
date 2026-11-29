"""Supervise one independent VRAM experiment and audit the recorded series offline."""

import argparse
import csv
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

MIB = 1 << 20
CAPACITY = 6144 * MIB
BLOCK = 256 * MIB
FRESH_NS = 500_000_000


def require(condition, message):
    if not condition:
        raise ValueError(message)


def ceil_mib(size):
    return (size + MIB - 1) // MIB


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def manifest(folder):
    return "".join(
        f"{digest(p)}  {p.name}\n"
        for p in sorted(folder.iterdir())
        if p.is_file() and p.name != "SHA256SUMS"
    )


def save_json(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n")


def sequence(pilot):
    if pilot:
        return ["baseline", "up", "down"]
    return (
        ["baseline"] * 6
        + ["up"] * 16
        + ["plateau"] * 3
        + ["down"] * 16
        + ["recovery"] * 6
    )


def audit_trace(raw, phases):
    require(len(raw) == len(phases), f"incomplete capture: {len(raw)}/{len(phases)}")
    rows, stack = [], []
    allocated = freed = end = 0
    limit = phases.count("up") * BLOCK
    for i, (record, phase) in enumerate(zip(raw, phases, strict=True)):
        row = {k: v if k == "phase" else int(v) for k, v in record.items()}
        require((row["sample"], row["phase"]) == (i, phase), f"unexpected sample {i}")
        require(
            end < row["start_ns"] <= row["end_ns"] <= row["start_ns"] + FRESH_NS,
            f"stale or unordered sample {i}",
        )
        end = row["end_ns"]
        require(
            row["ac_online"] == 1 and 0 <= row["temperature_c"] < 85,
            f"unsafe sample {i}",
        )
        require(MIB <= row["budget_bytes"] <= CAPACITY, f"invalid budget {i}")
        for key in ("usage_bytes", "global_bytes", "free_bytes", "reserved_bytes"):
            require(0 <= row[key] <= CAPACITY, f"invalid {key} at {i}")
        size = row["changed_bytes"]
        block = (size, row["heap"], row["memory_type"], row["type_flags"])
        if phase in ("up", "down"):
            require(
                size >= BLOCK and row["memory_type"] >= 0 and row["type_flags"] & 1,
                f"invalid block {i}",
            )
        if phase == "up":
            stack.append(block)
            allocated += 1
        elif phase == "down":
            require(stack.pop() == block, f"release mismatch {i}")
            freed += 1
        else:
            require(size == 0, f"unexpected allocation change {i}")
        require(
            (allocated, freed) == (row["allocated"], row["freed"]), f"event counts {i}"
        )
        require(
            len(stack) == row["blocks"]
            and sum(b[0] for b in stack) == row["live_bytes"]
            and row["live_bytes"] <= limit,
            f"live balance {i}",
        )
        rows.append(row)
    require(not stack and allocated == freed, "live allocations at end")
    for metric in ("usage_bytes", "global_bytes"):
        require(
            max(r[metric] for r in rows if r["phase"] == "up")
            > max(rows[0][metric], rows[-1][metric]),
            f"no rise and fall in {metric}",
        )
    return rows


def audit_guards(log, rows):
    guards = []
    for line in log.splitlines():
        if " GUARD " not in line:
            continue
        stamp, event, details = line.split(" ", 2)
        if event == "GUARD":
            guard = dict(pair.split("=") for pair in details.split())
            guards.append(
                {key: int(val) for key, val in guard.items()} | {"end": int(stamp)}
            )
    rising = [r for r in rows if r["phase"] == "up"]
    require(len(guards) == len(rising), "missing allocation guard")
    for g, r in zip(guards, rising, strict=True):
        require(
            rows[r["sample"] - 1]["end_ns"] < g["start"] <= g["end"] < r["start_ns"]
            and g["end"] - g["start"] <= FRESH_NS,
            "guard timestamp",
        )
        require(0 <= g["temp"] < 85 and g["ac"] == 1, "guard power or temperature")
        require(
            g["bytes"] == r["changed_bytes"]
            and g["bytes"] + g["live"] == r["live_bytes"]
            and (g["heap"], g["type"], g["flags"])
            == (r["heap"], r["memory_type"], r["type_flags"]),
            "guard block mismatch",
        )
        need = ceil_mib(g["bytes"])
        require(
            0 < g["budget"] <= CAPACITY
            and 0 <= g["usage"] <= CAPACITY
            and 0 <= g["global"] <= CAPACITY,
            "invalid guard memory",
        )
        require(
            need
            <= min(
                g["budget"] // MIB - ceil_mib(g["usage"]) - 512,
                4800 - ceil_mib(g["global"]),
            ),
            "guard headroom",
        )
    require(
        re.search(
            rf" CLEANUP allocated={len(rising)} freed={len(rising)} live=0\n\Z", log
        ),
        "missing successful teardown",
    )
    return guards


def inputs(rows, simulated):
    return [
        (
            r["budget_bytes"] // MIB,
            ceil_mib(r["usage_bytes"]),
            ceil_mib(r["global_bytes"]),
            1024 if simulated and r["phase"] == "plateau" else 0,
        )
        for r in rows
    ]


def reference(series):
    state = "Critical"
    streak = 0
    for index, (budget, usage, shared, pending) in enumerate(series):
        local, glob = max(0, budget - usage - 512), max(0, 4800 - shared)
        margin = max(0, min(local, glob) - pending)
        if margin <= 256:
            state, streak = "Critical", 0
        elif state == "Normal":
            state = "Elevated" if margin <= 800 else "Normal"
            streak = 0
        else:
            threshold, recovered = {
                "Critical": (384, "Elevated"),
                "Elevated": (1024, "Normal"),
            }[state]
            streak = streak + 1 if margin >= threshold else 0
            if streak == 3:
                state, streak = recovered, 0
        yield {
            "sample": index,
            "budget_mib": budget,
            "usage_mib": usage,
            "global_mib": shared,
            "pending_mib": pending,
            "local_margin": local,
            "global_margin": glob,
            "effective_margin": margin,
            "pressure": state,
            "required_128": str(margin >= 128).lower(),
            "optional_128": str(state == "Normal" and margin > 928).lower(),
        }


def evaluate(folder, cli, rows, name):
    series = inputs(rows, name == "simulated")
    data = "".join(",".join(map(str, sample)) + "\n" for sample in series)
    (folder / f"{name}-input.csv").write_text(data)
    output = folder / f"{name}-output.csv"
    with output.open("x") as out, (folder / f"{name}.log").open("x") as err:
        subprocess.run(
            [cli], input=data, text=True, stdout=out, stderr=err, timeout=8, check=True
        )
    with output.open() as stream:
        actual = list(csv.DictReader(stream))
    require(len(actual) == len(rows), f"{name} output row count")
    previous = "Critical"
    transitions = []
    for r, expected in zip(actual, reference(series), strict=True):
        require(
            r == {k: str(v) for k, v in expected.items()},
            f"{name} mismatch: {r} != {expected}",
        )
        if expected["pressure"] != previous:
            transitions.append(
                [
                    expected["sample"],
                    rows[expected["sample"]]["phase"],
                    previous,
                    expected["pressure"],
                    expected["effective_margin"],
                ]
            )
            previous = expected["pressure"]
    return {
        "states": len(actual),
        "admission_checks": 2 * len(actual),
        "transitions": transitions,
        "minimum_margin_mib": min(int(r["effective_margin"]) for r in actual),
    }


def ac_supply():
    supplies = Path("/sys/class/power_supply")
    online = [
        p / "online"
        for p in sorted(supplies.iterdir())
        if (p / "type").read_text().strip() == "Mains"
        and (p / "online").read_text().strip() == "1"
    ]
    require(online, "no online external mains supply")
    return online[0]


def capture(folder, probe, mode, ac):
    with (
        (folder / "telemetry.csv").open("xb") as out,
        (folder / "native.log").open("xb") as err,
    ):
        proc = subprocess.Popen(
            [probe, mode, ac],
            stdout=out,
            stderr=err,
            env=os.environ | {"DISABLE_MANGOHUD": "1"},
        )
        try:
            code = proc.wait(timeout=45 if mode == "full" else 20)
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=6)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    print("watchdog forced process teardown", file=sys.stderr)
        if code:
            raise RuntimeError(
                f"probe exit {code}: " + (folder / "native.log").read_text()[-1200:]
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("pilot", "full"))
    parser.add_argument("--output-parent", required=True, type=Path)
    parser.add_argument("--probe", required=True, type=Path)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--pilot", type=Path)
    args = parser.parse_args()
    folder = Path(tempfile.mkdtemp(prefix=args.mode + "-", dir=args.output_parent))
    print(folder, flush=True)
    info = {"mode": args.mode, "start_ns": time.monotonic_ns(), "status": "ERROR"}

    def interrupted(signum, frame):
        raise InterruptedError(f"signal {signum}")

    signal.signal(signal.SIGTERM, interrupted)
    try:
        probe, cli = args.probe.resolve(strict=True), args.cli.resolve(strict=True)
        info["identities"] = {p.name: digest(p) for p in (probe, cli, Path(__file__))}
        if args.mode == "full":
            require(
                args.pilot is not None
                and args.pilot.parent.resolve() == folder.parent.resolve(),
                "pilot from this experiment required",
            )
            require(
                (args.pilot / "SHA256SUMS").read_text() == manifest(args.pilot),
                "pilot hashes",
            )
            pilot = json.loads((args.pilot / "summary.json").read_text())
            require(
                pilot["status"] == "PASS"
                and pilot["mode"] == "pilot"
                and pilot["identities"] == info["identities"],
                "pilot gate failed",
            )
            info["pilot"] = args.pilot.name
        ac = ac_supply()
        info["ac_supply"] = str(ac)
        info["probe_environment"] = {"DISABLE_MANGOHUD": "1"}
        capture(folder, probe, args.mode, ac)
        with (folder / "telemetry.csv").open() as f:
            rows = audit_trace(list(csv.DictReader(f)), sequence(args.mode == "pilot"))
        guards = audit_guards((folder / "native.log").read_text(), rows)
        info.update(
            samples=len(rows),
            allocated=rows[-1]["allocated"],
            freed=rows[-1]["freed"],
            max_live_bytes=max(r["live_bytes"] for r in rows),
            min_budget_bytes=min(
                [r["budget_bytes"] for r in rows] + [g["budget"] for g in guards]
            ),
            max_local_bytes=max(
                [r["usage_bytes"] for r in rows] + [g["usage"] for g in guards]
            ),
            max_global_bytes=max(
                [r["global_bytes"] for r in rows] + [g["global"] for g in guards]
            ),
            max_temperature_c=max(
                [r["temperature_c"] for r in rows] + [g["temp"] for g in guards]
            ),
        )
        if args.mode == "full":
            for name in ("measured", "simulated"):
                info[name] = evaluate(folder, cli, rows, name)
        info.update(
            status="PASS", termination="sequence, cleanup and offline checks completed"
        )
    except (
        OSError,
        ValueError,
        KeyError,
        IndexError,
        TypeError,
        RuntimeError,
        subprocess.SubprocessError,
        KeyboardInterrupt,
    ) as exc:
        info["termination"] = f"{type(exc).__name__}: {exc}"
        print(info["termination"], file=sys.stderr)
    finally:
        info["end_ns"] = time.monotonic_ns()
        save_json(folder / "summary.json", info)
        (folder / "SHA256SUMS").write_text(manifest(folder))
    return int(info["status"] != "PASS")


if __name__ == "__main__":
    sys.exit(main())
