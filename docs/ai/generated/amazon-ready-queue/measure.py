"""Alternate whole-collection release builds on the same canonical fixture directory."""
import csv
import json
from pathlib import Path
import subprocess
import sys

fixture = Path(sys.argv[1]).resolve(strict=True)
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(["pair", "variant", "records", "elapsed_ns", "user_ns", "system_ns"])
for pair in range(-1, 8):
    variants = ("ready64", "main") if pair % 2 else ("main", "ready64")
    for variant in variants:
        data = json.loads(subprocess.check_output([f"target/amazon-ready-queue/{variant}", fixture]))
        assert data["records"] == 1_000_000
        writer.writerow([pair, variant, data["records"], *data["build_ns"]])
        sys.stdout.flush()
