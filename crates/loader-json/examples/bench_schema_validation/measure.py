"""Run after cargo build --release -p obj-cli. Pass the path to the release obj binary."""

import json
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile


def fixture(root):
    for directory in ["docs", "people"]:
        (root / directory).mkdir()
    (root / "people/p.json").write_text("{}")
    (root / "asset").touch()
    for i in range(2048):
        document = {
            "code": str(i // 2 if i < 128 else i),
            "year": i,
            "kind": "a",
            "author": "p",
            "email": "bad" if i % 31 == 0 else "a@example.org",
            "url": "https://example.org",
            "file": "../asset",
        }
        (root / f"docs/{i:05}.json").write_text(json.dumps(document))


def measure(binary, root, indexed):
    fields = {
        "code": {"type": "string", "unique": True, "required": True},
        "year": {"type": "integer"},
        "kind": {"type": "string", "enum": ["a"]},
        "author": {"type": "relation"},
        "email": {"type": "email"},
        "url": {"type": "url"},
        "file": {"type": "file", "path_check": "exists"},
    }
    config = {
        "collections": {
            "people": {"path": "people"},
            "docs": {
                "path": "docs",
                "schema": {"type": "object", "fields": fields},
                "fields": list(fields) if indexed else [],
                "relations": {"author": "people"},
                "auto_fts": False,
            },
        },
        "build": {"segment_records": 256},
        "cache": str(root / f"cache-{indexed}"),
    }
    path = root / "obj.json"
    path.write_text(json.dumps(config))
    args = [binary, "--config", path, "--collection", "docs", "--validate", "--format", "json"]
    if indexed:
        args.append("--no-schema-scan")
    samples = []
    for _ in range(6):
        result = subprocess.run(args, capture_output=True, text=True)
        if result.returncode != 2:
            raise RuntimeError(f"expected invalid records, exit {result.returncode}: {result.stderr}")
        row, = json.loads(result.stdout)
        assert (row["checked"], row["valid"], row["invalid"]) == (2048, 1858, 190)
        assert row["fs_stats_performed"] == 1
        assert (row["files_opened"] == 0) == indexed
        samples.append(row["elapsed_ns"])
    row["median_ms"] = statistics.median(samples[1:]) / 1e6
    row["indexed"] = indexed
    print(json.dumps(row))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="obj-schema-perf-") as directory:
        root = Path(directory)
        fixture(root)
        for indexed in (True, False):
            measure(Path(sys.argv[1]).resolve(), root, indexed)
