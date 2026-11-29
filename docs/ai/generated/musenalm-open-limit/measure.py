"""Compare four simultaneous opens with unrestricted opens at ten build workers."""

import csv
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

# Use the same seven collection sizes as the preceding M5 experiment.
COUNTS = runpy.run_path(str(Path(__file__).resolve().parents[1]
                            / "musenalm-open-path/measure.py"))["COUNTS"]


def measure(binaries, variant, traced, offset, workers):
    executable = variant + ("-traced" if traced else "")
    args = [binaries / executable, "full"]
    if traced:
        args.append(str(offset))
    run = subprocess.run(args, check=True, text=True, capture_output=True,
                         env={**os.environ, "PROFILE_WORKERS": str(workers)})
    data = json.loads(run.stdout)
    assert {name: count for name, count, _ in data["collections"]} == COUNTS
    opens = data["stages"]["open"]
    samples = sum((n + 7 - offset) // 8 for n in COUNTS.values()) if traced else 0
    assert opens["calls"] == samples
    admission = data["stages"].get("open_admission", {})
    assert admission.get("calls", 0) == (samples if variant == "four" else 0)
    return [*data["build_ns"], samples, opens["cpu_ns"], opens["worker_wall_ns"],
            admission.get("cpu_ns", 0), admission.get("worker_wall_ns", 0)]


def main():
    binaries = Path(sys.argv[1]).resolve()
    control = sys.argv[2:] == ["--four-worker-control"]
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["round", "workers", "variant", "instrument", "build_ns", "user_ns", "system_ns",
                     "sampled_opens", "open_cpu_ns", "open_wall_ns", "acquire_cpu_ns",
                     "acquire_wall_ns"])
    for repetition in range(-1, 8):
        modes = ["baseline", "four"]
        if repetition % 2:
            modes.reverse()
        instruments = (True, False) if repetition % 4 >= 2 else (False, True)
        for traced in ((False,) if control else instruments):
            for variant in modes:
                workers = 4 if control and variant == "baseline" else 10
                values = measure(binaries, variant, traced, max(0, repetition), workers)
                writer.writerow([repetition, workers, variant, "traced" if traced else "plain", *values])
                sys.stdout.flush()


if __name__ == "__main__":
    main()
