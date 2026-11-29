"""Audit one completed transaction pilot from its recorded events."""

import argparse
import json
import re
from pathlib import Path
from statistics import mean

MIB = 1 << 20
BLOCK = 256 * MIB


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def fields(line):
    return dict(re.findall(r"(\w+)=([^\s]+)", line))


def audit(folder, workers):
    events = (folder / "coordinator.log").read_text().splitlines()
    native = (folder / "native.log").read_text().splitlines()
    req, tickets, pending, confirmed, physical = {}, {}, {}, {}, {}
    tickets_seen, reservation_ids = set(), set()
    times = {k: [] for k in ("custody_mutex", "admission", "alloc", "free", "ipc_rtt")}
    readings, words = [], []
    peak = [0, 0, 0]
    seq = admitted = rejected = 0
    closed = plateau = passed = False
    last_stamp = -1
    for line in events:
        f = fields(line)
        event = f["event"]
        mono = int(line.split()[0])
        check(mono >= last_stamp, "out-of-order coordinator timestamp")
        last_stamp = mono
        rid, ticket = int(f.get("rid", 0)), int(f.get("ticket", 0))
        if event == "PENDING":
            raw_id = re.search(r"reservation=(ReservationId \{.*?\})", line).group(1)
            check(
                ticket not in tickets_seen
                and rid not in tickets
                and raw_id not in reservation_ids,
                "duplicate reservation or resource",
            )
            check(
                req[rid] == int(f["bytes"]), "admitted size differs from requirements"
            )
            tickets[rid] = ticket
            tickets_seen.add(ticket)
            reservation_ids.add(raw_id)
            pending[rid] = req[rid]
        elif event == "ADMISSION":
            if f["ok"] == "true":
                admitted += 1
            else:
                rejected += 1
            for key in ("admission", "custody_mutex"):
                times[key].append(int(f[key + "_ns"]))
        elif event == "ACK":
            seq += 1
            check(seq == int(f["seq"]) and f["denied"] == "false", "sequence or denial")
            op, value = f["op"], int(f["value"])
            if op == "PREP":
                check(
                    rid not in req and value == BLOCK, "invalid resource requirements"
                )
                req[rid] = value
            elif op == "ALLOC":
                check(
                    rid not in physical
                    and pending[rid] == value
                    and tickets[rid] == ticket,
                    "physical allocation lacks matching reservation",
                )
                physical[rid] = value
                words.append(int(f["words"]))
            elif op == "FREE":
                check(
                    confirmed[rid] == physical.pop(rid) == value
                    and tickets[rid] == ticket,
                    "destruction lacks confirmed owner",
                )
            else:
                check(op == "SAMPLE", "unexpected operation")
            check(
                [sum(pending.values()), sum(confirmed.values()), sum(physical.values())]
                == [int(f[k]) for k in ("pending", "confirmed", "physical")],
                "ledger mismatch",
            )
            readings.append(
                tuple(int(f[k]) for k in ("budget", "local", "global", "temp"))
            )
            if op in ("ALLOC", "FREE"):
                times[op.lower()].append(int(f["service_ns"]))
            times["ipc_rtt"].append(int(f["ipc_rtt_ns"]))
        elif event == "Confirmed":
            check(
                ticket == tickets[rid] and pending[rid] == physical[rid],
                "premature confirmation",
            )
            confirmed[rid] = pending.pop(rid)
        elif event == "Released":
            check(
                rid not in physical and tickets[rid] == ticket,
                "premature accounting release",
            )
            del confirmed[rid]
        elif event == "PLATEAU":
            check(
                not pending and len(confirmed) == workers and physical == confirmed,
                "plateau",
            )
            plateau = True
        elif event == "CLOSED":
            check(not pending and not confirmed and not physical, "residual balance")
            check(
                all(int(f[k]) == 0 for k in ("physical", "pending", "confirmed")),
                "closure",
            )
            closed = True
        elif event == "PASS":
            check(closed and plateau and int(f["workers"]) == workers, "premature pass")
            passed = True
        else:
            check(event in ("WIRE", "OWNER_EXIT"), "unexpected transition: " + event)
        balances = [sum(x.values()) for x in (pending, confirmed, physical)]
        check(
            balances[2] <= sum(balances[:2]) <= workers * BLOCK, "reservation invariant"
        )
        peak = list(map(max, peak, balances))
    guards = [fields(x) for x in native if " GUARD " in x]
    check(
        len(guards) == workers and {int(g["ticket"]) for g in guards} == tickets_seen,
        "guards",
    )
    for g in guards:
        charge, budget, local, shared, temp = (
            int(g[k]) for k in ("charge", "budget", "local", "global", "temp")
        )
        check(
            charge == workers * BLOCK and int(g["ac"]) == 1, "guard accounting or power"
        )
        check(
            budget // MIB >= (local + MIB - 1) // MIB + 512 + charge // MIB
            and 4800 >= (shared + MIB - 1) // MIB + charge // MIB,
            "guard headroom",
        )
        readings.append((budget, local, shared, temp))
    check(all(0 <= x[3] < 85 for x in readings), "temperature")
    receipt = (folder / "owner-receipt.txt").read_text().split()
    check(
        len(receipt) == 5
        and receipt[0] == "CLEAN"
        and receipt[2:] == [str(workers), str(workers), "0"],
        "unbalanced owner receipt",
    )
    check(
        any(
            "GPU pci=00000000:01:00.0" in x and "heap_bytes=6442450944" in x
            for x in native
        ),
        "GPU identity",
    )
    check(
        not any(
            "Insert instance layer" in x or "Insert device layer" in x for x in native
        ),
        "unexpected inserted Vulkan layer",
    )
    check(
        passed and (admitted, rejected) == (workers, 0) and len(words) == workers,
        "incomplete pilot",
    )
    points = [fields(x) for x in native if " READBACK " in x]
    check(len(points) == sum(words), "readback observation count")
    by_ticket = {}
    for p in points:
        tk = int(p["ticket"])
        check(
            tk in tickets_seen and int(p["actual"]) == 0x84B00000 + tk, "readback value"
        )
        by_ticket.setdefault(tk, []).append(int(p["offset"]))
    check(
        all(offsets == [0, BLOCK // 2, BLOCK - 4] for offsets in by_ticket.values()),
        "readback offsets",
    )
    return {
        "workers": workers,
        "admitted": admitted,
        "rejected": rejected,
        "peak_pending_bytes": peak[0],
        "peak_confirmed_bytes": peak[1],
        "peak_physical_bytes": peak[2],
        "min_budget_bytes": min(x[0] for x in readings),
        "max_local_bytes": max(x[1] for x in readings),
        "max_global_bytes": max(x[2] for x in readings),
        "max_temp_c": max(x[3] for x in readings),
        "readback_words": sum(words),
        "operations": seq,
        "final_resources": len(physical),
        "final_pending": len(pending),
        "final_confirmed": len(confirmed),
        "latency_ns": {
            k: {"count": len(v), "mean": mean(v), "max": max(v)}
            for k, v in times.items()
        },
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("workers", type=int, choices=[1, 2, 4])
    args = parser.parse_args()
    print(json.dumps(audit(args.folder, args.workers), indent=2))
