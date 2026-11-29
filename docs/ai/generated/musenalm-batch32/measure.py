"""Run the two release binaries on warm caches in alternating order."""
import csv
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys

artifacts = Path(__file__).resolve().parents[1]
counts = runpy.run_path(str(artifacts / "musenalm-open-path/measure.py"))["COUNTS"]
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(["round", "files_per_batch", "elapsed_ns", "user_ns", "system_ns",
                 "contents_elapsed_ns"])
for pair in range(-1, 20):
    for cap in ((32, 64) if pair % 2 == 0 else (64, 32)):
        out = subprocess.check_output([f"target/batch32/batch-{cap}", "full"],
                                      env={**os.environ, "PROFILE_WORKERS": "10"})
        result = json.loads(out)
        assert {name: count for name, count, _ in result["collections"]} == counts
        contents = next(times for name, _, times in result["collections"] if name == "contents")
        writer.writerow([pair, cap, *result["build_ns"], contents[0]])
        sys.stdout.flush()
