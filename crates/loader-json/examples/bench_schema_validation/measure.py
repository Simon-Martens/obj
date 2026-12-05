"""Run after cargo build --release -p obj-cli. Pass the path to the release obj binary."""

import argparse
import json
from pathlib import Path
import statistics
import subprocess
import tempfile


def fixture(root, extensions=False, repeated=False):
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
        if extensions:
            document["payload"] = "eyJzdWIiOjF9" if i % 2 == 0 else "e30"
            if repeated:
                document["year"] %= 16
        (root / f"docs/{i:05}.json").write_text(json.dumps(document))


def measure(binary, root, indexed, extensions, workers, nested_unique):
    fields = {
        "code": {"type": "string", "unique": True, "required": True},
        "year": {"type": "integer"},
        "kind": {"type": "string", "enum": ["a"]},
        "author": {"type": "relation"},
        "email": {"type": "email"},
        "url": {"type": "url"},
        "file": {"type": "file", "path_check": "exists"},
    }
    if extensions:
        # Keep the original schema workload reproducible and time the new rules separately.
        fields = {
            "year": {"type": "number", "number": {"multiple_of": "2"}},
            "payload": {"type": "string", "content": {
                "encoding": "base64url", "media_type": "application/json",
                "schema": {"type": "object", "fields": {"sub": {"type": "integer", "required": True}}},
            }},
        }
        if nested_unique:
            fields["payload"]["content"]["schema"]["fields"]["sub"]["unique"] = True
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
    if workers is not None:
        config["build"]["workers"] = workers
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
        expected = (2048, 1024, 1024) if extensions else (2048, 1858, 190)
        if nested_unique:
            expected = (2048, 0, 2048)
        assert (row["checked"], row["valid"], row["invalid"]) == expected
        assert row["fs_stats_performed"] == (0 if extensions else 1)
        assert (row["files_opened"] == 0) == indexed
        samples.append(row["elapsed_ns"])
    row["median_ms"] = statistics.median(samples[1:]) / 1e6
    row["indexed"] = indexed
    print(json.dumps(row))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--extensions", action="store_true", help="measure multiple_of and embedded JSON")
    parser.add_argument("--repeated", action="store_true", help="limit the numeric dictionary to 16 values")
    parser.add_argument("--nested-unique", action="store_true", help="also check uniqueness in the embedded JSON")
    parser.add_argument("--workers", type=int)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="obj-schema-perf-") as directory:
        root = Path(directory)
        extensions = args.extensions or args.nested_unique
        fixture(root, extensions, args.repeated)
        for indexed in (True, False):
            measure(args.binary.resolve(), root, indexed, extensions, args.workers, args.nested_unique)
