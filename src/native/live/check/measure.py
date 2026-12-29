"""Run bench.sh first, then pin this script with taskset on a performance core."""

import os
import statistics
import subprocess
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[4]
target = Path(os.getenv("CARGO_TARGET_DIR", root / "target")).resolve()
event = os.getenv("PERF_EVENT", "cpu_core/LLC-load-misses/u")


def run(path, name, op, mode, batches, perf):
    cmd = [target / "release" / f"bench-{name}", op, mode, str(batches)]
    if perf:
        cmd = [
            "perf", "stat", "-x,", "-e", event, "-D", "-1",
            "--control=fifo:ctl,ack", "--", *cmd, "ctl", "ack",
        ]
    out = subprocess.run(cmd, cwd=path, text=True, capture_output=True)
    if out.returncode:
        raise RuntimeError(out.stderr)
    count, _, elapsed, _, _, checksum = out.stdout.split()
    if perf:
        misses = next(s.split(",")[0] for s in out.stderr.splitlines() if event in s)
        return int(misses) / int(count), checksum
    return float(elapsed), checksum


with tempfile.TemporaryDirectory(dir=target) as temp:
    for pipe in ["ctl", "ack"]:
        os.mkfifo(Path(temp) / pipe)
    for mode in ["tight", "pressure"]:
        for op in ["lookup", "scan", "update", "undo"]:
            batches = 128 if mode == "pressure" else 1024
            for perf in [False, True]:
                samples = {"fast": [], "live": []}
                checksums = set()
                for i in range(2 if perf else 4):
                    for name in list(samples)[::(-1 if i % 2 else 1)]:
                        value, checksum = run(temp, name, op, mode, batches, perf)
                        samples[name].append(value)
                        checksums.add(checksum)
                assert len(checksums) == 1, checksums
                units = "LLC-load-misses/op" if perf else "ns/op"
                values = [round(statistics.median(v), 3) for v in samples.values()]
                print(mode, op, units, dict(zip(samples, values)), flush=True)
