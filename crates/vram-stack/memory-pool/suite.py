"""Generate synthetic CPU traces once and compare both policies on identical inputs."""

import argparse
import csv
import hashlib
import itertools
import subprocess
from pathlib import Path
from random import Random
from time import perf_counter_ns

MIB = 1 << 20
ALIGNS = (1, 16, 256, 4096, 65536, 262144)
SEED = 0x85ACA5E


def trace(name, seed):
    rng = Random(seed)
    ops = []
    live = set()

    def alloc(slot, size):
        if slot in live:
            raise ValueError("duplicate logical slot")
        live.add(slot)
        ops.append(f"A {slot} {size} {rng.choice(ALIGNS)}")

    def free(slot):
        live.remove(slot)
        ops.append(f"F {slot}")

    if name in ("sequential", "reverse"):
        for _ in range(4):
            for slot in range(180):
                alloc(slot, rng.randrange(32768, 2 * MIB))
            for slot in range(180) if name == "sequential" else reversed(range(180)):
                free(slot)
    elif name == "interleaved":
        for _ in range(6200):
            slot = rng.randrange(320)
            if slot in live:
                free(slot)
            else:
                alloc(slot, rng.randrange(256, 3 * MIB))
    elif name == "adversarial":
        for _ in range(4):
            for slot in range(224):
                base = (1536 if slot % 2 == 0 else 320) * 1024
                alloc(slot, base + rng.randrange(-32768, 32768))
            for slot in range(0, 224, 2):
                free(slot)
            for slot in range(224, 336):
                alloc(slot, rng.randrange(1680 * 1024, 2176 * 1024))
            for slot in range(1, 224, 2):
                free(slot)
            for slot in range(224, 336):
                free(slot)
    elif name == "reuse":
        for _ in range(160):
            for slot in range(24):
                alloc(slot, rng.randrange(1, 384 * 1024))
            slots = list(range(24))
            rng.shuffle(slots)
            for slot in slots:
                free(slot)
    else:
        raise ValueError(name)
    for slot in sorted(live):
        free(slot)
    return "\n".join(ops) + "\n"


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("results", type=Path)
    args = parser.parse_args()
    out = args.results
    traces = out / "traces"
    traces.mkdir()
    workloads = ("sequential", "reverse", "interleaved", "adversarial", "reuse")
    for i, name in enumerate(workloads):
        # Sequential and reverse share the same allocation stream.
        (traces / (name + ".trace")).write_text(
            trace(name, SEED + (0 if i == 1 else i))
        )
    sums = {p: sha(p) for p in sorted(traces.glob("*.trace"))}
    (traces / "SHA256SUMS").write_text(
        "".join(f"{h}  {p.name}\n" for p, h in sums.items())
    )
    writer = None
    with (out / "matrix.csv").open("x") as f:
        for number, (parent, workload, workers) in enumerate(
            itertools.product((4, 16, 64, 256), workloads, (1, 2, 4, 6, 12))
        ):
            path = traces / (workload + ".trace")
            fits = ("first", "best") if number % 2 == 0 else ("best", "first")
            for fit in fits:
                start = perf_counter_ns()
                run = subprocess.run(
                    [args.binary.resolve(), path, str(parent), fit, str(workers)],
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=90,
                )
                if run.returncode:
                    raise RuntimeError(
                        f"{parent}/{workload}/{workers}/{fit}: {run.stderr}"
                    )
                row = {
                    "parent_mib": parent,
                    "workload": workload,
                    "workers": workers,
                    "fit": fit,
                    "trace_sha256": sums[path],
                    "process_ns": perf_counter_ns() - start,
                }
                row.update(
                    {
                        k: int(v)
                        for k, v in (
                            line.split("=") for line in run.stdout.splitlines()
                        )
                    }
                )
                if not writer:
                    writer = csv.DictWriter(f, fieldnames=list(row))
                    writer.writeheader()
                writer.writerow(row)
                f.flush()
    if any(sha(p) != h for p, h in sums.items()):
        raise ValueError("trace changed during execution")


if __name__ == "__main__":
    main()
