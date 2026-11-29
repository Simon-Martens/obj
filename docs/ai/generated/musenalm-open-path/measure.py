"""Run the six saved release binaries from the root of the measurement checkout."""

import csv
import json
import os
from pathlib import Path
import subprocess
import sys


COUNTS = {
    "agents": 4010,
    "contents": 133948,
    "entries": 4928,
    "items": 4180,
    "pages": 8,
    "places": 210,
    "series": 1202,
}


def last_worker_open_ns(log):
    """Sum the open time of the last-finishing worker in each serial collection."""
    groups = []
    workers = []
    for line in log.splitlines():
        if line.startswith("WORK "):
            fields = line.split()
            workers.append((int(fields[1]), int(fields[4])))
        elif line.startswith("PHASE "):
            groups.append(max(workers)[1])
            workers.clear()
    assert len(groups) == len(COUNTS)
    return sum(groups)


def measure(binaries, workers, variant, traced, offset):
    suffix = "-traced" if traced else ""
    command = [binaries / (variant + suffix), "full"]
    if traced:
        command.append(str(offset))
    process = subprocess.run(
        command, env={**os.environ, "PROFILE_WORKERS": str(workers)},
        capture_output=True, text=True, check=True,
    )
    data = json.loads(process.stdout)
    assert {name: count for name, count, _ in data["collections"]} == COUNTS
    stage = data["stages"]["open"]
    expected = sum((n + 7 - offset) // 8 for n in COUNTS.values())
    assert stage["calls"] == (expected if traced else 0)
    last = last_worker_open_ns(process.stderr) if traced else 0
    return [*data["build_ns"], stage["cpu_ns"], stage["calls"], last]


def main():
    binaries = Path(sys.argv[1]).resolve()
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow([
        "round", "workers", "variant", "instrument", "build_ns", "user_ns",
        "system_ns", "open_cpu_ns", "sampled_opens", "last_worker_open_ns",
    ])
    variants = ["original", "canonical", "openat"]
    for repetition in range(-1, 8):
        offset = max(repetition, 0)
        for index, workers in enumerate((10, 1) if repetition % 2 else (1, 10)):
            shift = (offset + index) % 3
            order = variants[shift:] + variants[:shift]
            if repetition % 2:
                order.reverse()
            instruments = (True, False) if (repetition + index) % 2 else (False, True)
            for traced in instruments:
                for variant in order:
                    values = measure(binaries, workers, variant, traced, offset)
                    writer.writerow([
                        repetition, workers, variant, "traced" if traced else "plain", *values,
                    ])
                    sys.stdout.flush()


if __name__ == "__main__":
    main()
