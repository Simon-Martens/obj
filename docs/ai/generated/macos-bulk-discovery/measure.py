"""Alternate complete warm-cache builds, checking a digest of every catalog entry."""
import csv
import json
import os
from pathlib import Path
import subprocess
import sys

fixture = Path(sys.argv[1]).resolve(strict=True)
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(["round", "walker", "records", "walk_sort_ns", "build_ns", "user_ns",
                 "system_ns", "catalog_digest"])
digest = None
for pair in range(-1, 6):
    for name in (("main", "bulk") if pair % 2 == 0 else ("bulk", "main")):
        result = json.loads(subprocess.check_output([f"target/bulk-bench/{name}", fixture],
                                                   env={**os.environ, "REQUIRE_BULK": "1"}))
        assert result["records"] == 1_000_000
        if digest is None:
            digest = result["catalog_digest"]
        assert result["catalog_digest"] == digest
        writer.writerow([pair, name, result["records"], result["walk_ns"], *result["build_ns"],
                         digest])
        sys.stdout.flush()
