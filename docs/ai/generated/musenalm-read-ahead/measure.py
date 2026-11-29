"""Run matched full-index builds. Round -1 warms the fixture and is excluded."""
import csv
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

directory = Path(__file__).resolve().parent
expected = runpy.run_path(str(directory.parent / "musenalm-open-path/measure.py"))["COUNTS"]
binaries = Path(sys.argv[1]).resolve()
diagnostic = "--diagnostic" in sys.argv[2:]
variants = ["ahead", "four"] if diagnostic else ["baseline", "ahead", "four"]
writer = csv.writer(sys.stdout, lineterminator="\n")
columns = ["round", "variant", "build_ns", "user_ns", "system_ns", "ready", "requested"]
writer.writerow(columns + (["peak_readers"] if diagnostic else []))
for repetition in range(-1, 12):
    shift = (max(0, repetition) // 2) % len(variants)
    order = variants[shift:] + variants[:shift]
    if repetition % 2:
        order.reverse()
    for variant in order:
        suffix = "-probe" if diagnostic else ""
        process = subprocess.run([binaries / (variant + suffix), "full"], check=True,
                                 capture_output=True, text=True,
                                 env={**os.environ, "PROFILE_WORKERS": "10"})
        result = json.loads(process.stdout)
        assert {name: count for name, count, _ in result["collections"]} == expected
        ready, requested = result.get("read_ahead", [0, 0])
        if diagnostic:
            assert requested > 0 and 0 <= ready <= requested
            assert 0 < result["peak_readers"] <= (4 if variant == "four" else 10)
        writer.writerow([repetition, variant, *result["build_ns"], ready, requested]
                        + ([result["peak_readers"]] if diagnostic else []))
        sys.stdout.flush()
