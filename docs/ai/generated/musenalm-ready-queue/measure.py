"""Warm-cache release builds. Pass --repeat for matched pairs, or --probe for queue counters."""
import csv
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

root = Path(__file__).resolve().parent.parent
counts = runpy.run_path(str(root / "musenalm-open-path/measure.py"))["COUNTS"]
directory = Path(sys.argv[1]).resolve()
mode = sys.argv[2:]
probe = mode == ["--probe"]
assert mode in ([], ["--repeat"], ["--probe"])
variants = ["original", "read-ahead", "assigned", "shared"] if not mode else ["assigned", "shared"]
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(["round", "variant", "elapsed_ns", "user_ns", "system_ns", "batches",
                 "empty_requests", "other_ready", "cross_lane"])
for repetition in range(-1, 8 if mode else 12):
    # The four-variant order balances position and immediate predecessor over each four rounds.
    offsets = [0, 1, 3, 2] if len(variants) == 4 else [0, 1]
    for offset in offsets:
        variant = variants[(repetition + offset) % len(variants)]
        executable = variant + ("-probe" if probe else "")
        out = subprocess.check_output([directory / executable, "full"], text=True,
                                      env={**os.environ, "PROFILE_WORKERS": "10"})
        data = json.loads(out)
        assert {k: n for k, n, _ in data["collections"]} == counts
        counters = data.get("queue", [0, 0, 0, 0])
        if probe:
            batches, empty, elsewhere, cross = counters
            assert 0 <= elsewhere <= empty <= batches and 0 <= cross <= batches and batches > 0
            assert (cross == 0 if variant == "assigned" else elsewhere == 0)
        writer.writerow([repetition, variant, *data["build_ns"], *counters])
        sys.stdout.flush()
