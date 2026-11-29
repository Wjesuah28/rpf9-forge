#!/usr/bin/env python3
"""Build and run the bounded offscreen Vulkan workload on a monitored Linux host."""

import argparse
import fcntl
import json
import os
import re
import shlex
import signal
import socket
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

NATIVE = Path(__file__).resolve().parent
WORKSPACE = NATIVE.parent.parent
RETENTION = WORKSPACE / "physical-retention-decoupled"
REPO = WORKSPACE.parent.parent
SYSFS = Path("/sys")
MIB = 1 << 20
SENSOR_INTERVAL = 0.25
AC_INTERVAL_NS = 1_000_000_000


class SafetyError(RuntimeError):
    pass


def build_commands(cc, build):
    return [
        ["cargo", "build", "--offline", "--locked", "--release", "-p", "vulkan-imv",
         "--target-dir", build / "cargo"],
        *[
            ["glslc", NATIVE / shader, "-o", build / f"{shader}.spv"]
            for shader in ("scene.vert", "scene.frag")
        ],
        [
            *cc, "-std=c23", "-O2", "-Wall", "-Wextra", "-Werror",
            NATIVE / "imv_owner.c", "-o", build / "imv_owner", "-lvulkan",
        ],
        [*cc, "-std=gnu11", "-O2", RETENTION / "ac-reader.c", "-o", build / "ac-reader"],
    ]


def ac_path(explicit):
    if explicit:
        return explicit
    candidates = [
        path / "online" for path in (SYSFS / "class/power_supply").glob("*")
        if (path / "type").read_text().strip() == "Mains"
    ]
    if len(candidates) != 1:
        raise SafetyError("no hay una entrada AC inequívoca, indica --ac-online")
    return candidates[0]


def receive_line(channel):
    # The helper writes at most one short line for each request.
    data = channel.recv(1)
    while data and not data.endswith(b"\n") and len(data) < 384:
        byte = channel.recv(1)
        if not byte:
            break
        data += byte
    if not data.endswith(b"\n"):
        raise SafetyError("respuesta del lector AC incompleta")
    return data.decode("ascii").split()


@contextmanager
def start_ac_reader(build, path):
    token = uuid.uuid4().hex
    lock = build / "ac.lock"
    env = os.environ | {
        "RETENTION_LOCK_PATH": str(lock),
        "RETENTION_SESSION": token,
        "RETENTION_BOOT": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
    }
    with open(lock, "xb", opener=private_file) as hold, (build / "ac.log").open("wb") as errors:
        fcntl.flock(hold, fcntl.LOCK_EX | fcntl.LOCK_NB)
        channel, peer = socket.socketpair()
        with channel, peer:
            channel.settimeout(0.5)
            child = subprocess.Popen(
                [build / "ac-reader", "1", path],
                stdin=hold, stdout=peer, stderr=errors, env=env,
            )
            peer.close()
            try:
                hello = receive_line(channel)
                if hello != ["HELLO", str(child.pid)]:
                    raise SafetyError("identidad del lector AC inválida")
                channel.sendall(b"START 0 0 0 0 0\n")
                ready = receive_line(channel)
                if len(ready) != 2 or ready[0] != "AC_READY":
                    raise SafetyError("el lector AC no está listo")
                yield AcReader(channel, token, int(ready[1]))
            finally:
                try:
                    channel.sendall(b"FINISH\n")
                    child.wait(timeout=0.5)
                except (OSError, subprocess.TimeoutExpired):
                    child.kill()
                    child.wait()


def private_file(path, flags):
    return os.open(path, flags | os.O_CLOEXEC, 0o600)


class AcReader:
    def __init__(self, channel, token, issued):
        self.channel = channel
        self.token = token
        self.issued = issued
        self.sequence = 0

    def sample(self, stop):
        remaining = (self.issued + AC_INTERVAL_NS - time.monotonic_ns()) / AC_INTERVAL_NS
        if stop.wait(max(0, remaining)):
            return None
        begin = time.monotonic_ns()
        self.channel.sendall(f"TEL1 Q {self.token} 1 {self.sequence} 1 {begin} 0 0 0 0 0 0 0 0\n".encode())
        reply = receive_line(self.channel)
        expected = ["TEL1", "R", self.token, "1", str(self.sequence), "1"]
        if len(reply) != 15 or reply[:6] != expected:
            raise SafetyError("respuesta del lector AC fuera de secuencia")
        started, ended = map(int, reply[6:8])
        if (not begin <= started <= ended <= time.monotonic_ns()
                or ended - begin > 500_000_000
                or reply[8:] != ["1", "2", "0", str(0x310A), "0", "0", "1"]):
            raise SafetyError("AC != 1 o lectura AC inválida")
        self.issued = ended
        self.sequence += 1
        return started


def sample_sensors(args):
    begun = time.monotonic_ns()
    cpu = int(args.cpu_temp.read_text().strip())
    if cpu >= 95_000 or cpu <= 0:
        raise SafetyError(f"temperatura CPU fuera de rango ({cpu / 1000:g} °C)")
    nvidia = subprocess.run(
        [
            "nvidia-smi", "--id", args.gpu, "--query-gpu=pci.bus_id,memory.used,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
        check=True, capture_output=True, text=True, timeout=0.4,
    )
    pci, used, gpu = (item.strip() for item in nvidia.stdout.strip().split(","))
    if not re.fullmatch(r"[0-9A-Fa-f]{4,8}:[0-9A-Fa-f]{2}:[0-9A-Fa-f]{2}\.[0-7]", pci):
        raise SafetyError("PCI de NVIDIA inválido")
    if not 0 < int(gpu) < 85:
        raise SafetyError(f"temperatura GPU fuera de rango ({gpu} °C)")
    if not 0 <= int(used) <= 6144:
        raise SafetyError(f"uso global de VRAM fuera de rango ({used} MiB)")
    if time.monotonic_ns() - begun > 500_000_000:
        raise SafetyError("lectura térmica/VRAM caducada")
    return begun, pci, int(used) * MIB


def run_monitored(args, build, reader):
    stop = threading.Event()
    first_ac = reader.sample(stop)
    sensors_at, pci, memory = sample_sensors(args)
    owner_args = [
        build / "cargo/release/vulkan-imv", build / "imv_owner", str(args.frames),
        args.mode, pci, str(args.shader_iters), build / "scene.vert.spv", build / "scene.frag.spv",
    ]
    owner_env = os.environ | {"DISABLE_MANGOHUD": "1", "MANGOHUD": "0"}
    with subprocess.Popen(
        owner_args, stdin=subprocess.PIPE, start_new_session=True, env=owner_env
    ) as child:
        lock = threading.Lock()
        failure = []

        def send(line):
            with lock:
                if child.poll() is None:
                    child.stdin.write(f"{line}\n".encode())
                    child.stdin.flush()

        def guard(measure):
            try:
                measure()
            except (OSError, ValueError, subprocess.SubprocessError, SafetyError) as error:
                if not stop.is_set() and child.poll() is None:
                    failure.append(error)
                    stop.set()
                    try:
                        send("STOP monitor")
                    except OSError:
                        pass

        def power():
            while (captured := reader.sample(stop)) is not None:
                send(f"AC 1 {captured}")

        def thermals():
            due = time.monotonic()
            while not stop.wait(max(0, due - time.monotonic())):
                began, device, used = sample_sensors(args)
                if device != pci:
                    raise SafetyError("cambió el dispositivo NVIDIA monitorizado")
                send(f"SENSORS {began} {used}")
                due = max(due + SENSOR_INTERVAL, time.monotonic())

        monitors = [
            threading.Thread(target=guard, args=(measure,), daemon=True)
            for measure in (power, thermals)
        ]
        try:
            send(f"AC 1 {first_ac}")
            send(f"SENSORS {sensors_at} {memory}")
            for monitor in monitors:
                monitor.start()
            while child.poll() is None and not stop.wait(SENSOR_INTERVAL):
                pass
            returncode = child.wait(timeout=6)
            if failure:
                raise SafetyError(str(failure[0]))
            return returncode
        except KeyboardInterrupt:
            try:
                send("STOP interrupt")
                child.wait(timeout=6)
            except (OSError, subprocess.TimeoutExpired):
                kill_group(child)
            return 130
        except (OSError, subprocess.TimeoutExpired):
            kill_group(child)
            if failure:
                raise SafetyError(str(failure[0])) from None
            raise
        finally:
            stop.set()
            for monitor in monitors:
                if monitor.is_alive():
                    monitor.join(timeout=1)


def kill_group(child):
    try:
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    child.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true", help="show build commands without running them")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--paced-60fps", dest="mode", action="store_const", const="--paced-60fps")
    modes.add_argument("--unpaced", dest="mode", action="store_const", const="--unpaced")
    parser.set_defaults(mode="--paced-60fps")
    parser.add_argument("--frames", type=int, default=300)
    parser.add_argument("--shader-iters", type=int, default=8)
    parser.add_argument("--gpu", default="0", help="NVIDIA index or UUID")
    parser.add_argument("--ac-online", type=Path)
    parser.add_argument("--cpu-temp", type=Path, default=SYSFS / "class/thermal/thermal_zone2/temp")
    args = parser.parse_args()
    if not 1 <= args.frames <= 36_000 or not 0 <= args.shader_iters <= 256:
        parser.error("--frames must be 1..36000 and --shader-iters must be 0..256")
    cc = shlex.split(os.environ.get("CC", "cc"))
    if not cc:
        parser.error("CC is empty")
    if args.dry_run:
        commands = build_commands(cc, Path("target/<temp>"))
        print(json.dumps({
            "build": [
                [str(arg.relative_to(REPO)) if isinstance(arg, Path) and arg.is_absolute() else str(arg)
                 for arg in command]
                for command in commands
            ],
            "mode": args.mode,
            "frames": args.frames,
            "shader_iters": args.shader_iters,
        }))
        return 0
    try:
        scratch = WORKSPACE / "target"
        scratch.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="vulkan-imv-", dir=scratch) as temp:
            build = Path(temp)
            for command in build_commands(cc, build):
                subprocess.run(command, cwd=WORKSPACE, check=True)
            with start_ac_reader(build, ac_path(args.ac_online)) as reader:
                return run_monitored(args, build, reader)
    except (OSError, ValueError, subprocess.SubprocessError, SafetyError) as error:
        parser.exit(1, f"IMV: {error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
