"""Compare warm-cache untraced macOS builds. Run from the worktree root."""
import csv
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import sys

artifacts = Path(__file__).resolve().parents[1]
counts = runpy.run_path(str(artifacts / "musenalm-open-path/measure.py"))["COUNTS"]
out = Path("target/per-file")
variants = ["original", "batched", "direct-batch", "file"]
paired = sys.argv[1:] == ["--repeat"]
assert paired or not sys.argv[1:]
if paired:
    variants = ["direct-batch", "file"]
writer = csv.writer(sys.stdout, lineterminator="\n")
columns = ["round", "variant", "elapsed_ns", "user_ns", "system_ns", "contents_elapsed_ns"]
writer.writerow(columns + (["voluntary_switches", "involuntary_switches"] if paired else []))
for repetition in range(-1, 8 if paired else 12):
    # Rotate a balanced order, covering position and immediate predecessor.
    for offset in ([0, 1] if paired else [0, 1, 3, 2]):
        variant = variants[(repetition + offset) % len(variants)]
        command = [out / variant, "full"]
        if paired:
            command = ["/usr/bin/time", "-l", *command]
        process = subprocess.run(command, capture_output=True, text=True, check=True,
                                 env={**os.environ, "PROFILE_WORKERS": "10", "LC_ALL": "C"})
        data = json.loads(process.stdout)
        assert {name: count for name, count, _ in data["collections"]} == counts
        contents = next(times for name, _, times in data["collections"] if name == "contents")
        row = [repetition, variant, *data["build_ns"], contents[0]]
        if paired:
            for kind in ["voluntary", "involuntary"]:
                match = re.search(r"^\s*(\d+)\s+" + kind + " context switches", process.stderr, re.M)
                row.append(int(match.group(1)))
        writer.writerow(row)
        sys.stdout.flush()
