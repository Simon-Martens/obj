"""Compare metadata-only directory scans; excludes sorting, content reads and indexing."""
import csv
from pathlib import Path
import subprocess
import sys

fixture = Path(sys.argv[1]).resolve(strict=True)
writer = csv.writer(sys.stdout, lineterminator="\n")
writer.writerow(["round", "method", "elapsed_ns", "files", "bytes", "name_size_mtime_digest"])
expected = None
for pair in range(-1, 4):
    for method in (("bulk", "stat") if pair % 2 else ("stat", "bulk")):
        result = subprocess.check_output(["target/bulk-bench/attributes", method, fixture], text=True)
        elapsed, *metadata = result.strip().split(",")
        if expected is None:
            expected = metadata
        assert metadata == expected and metadata[0] == "1000000"
        writer.writerow([pair, method, elapsed, *metadata])
        sys.stdout.flush()
