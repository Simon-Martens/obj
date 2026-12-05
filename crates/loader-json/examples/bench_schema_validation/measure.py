"""Run after cargo build --release -p obj-cli. Pass the path to the release obj binary."""

import argparse
import json
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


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
    samples, wall = [], []
    for _ in range(6):
        start = time.perf_counter_ns()
        result = subprocess.run(args, capture_output=True, text=True)
        wall.append((time.perf_counter_ns() - start) / 1e6)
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
    row["wall_ms"] = statistics.median(wall[1:])
    row["indexed"] = indexed
    print(json.dumps(row))


def measure_large(binary, root, workers, baseline):
    """Measure a wide unindexed schema, mixed filtered queries, and schema-free control."""
    docs = root / "docs"
    docs.mkdir()
    fields = {f"label{i}": {"type": "string", "required": True,
                             "string": {"min_chars": 2}} for i in range(10)}
    fields.update({
        "day": {"type": "date", "temporal": {"min": "2000-01-01"}},
        "n": {"type": "number", "number": {"multiple_of": "2"}},
        "tags": {"type": "array", "items": {"type": "string"},
                 "contains": {"type": "string", "enum": ["good"]}},
        "gate": {"type": "bool", "enum": [True]},
        "id_key": {"type": "integer", "unique": True},
    })
    for i in range(10000):
        row = dict.fromkeys((f"label{j}" for j in range(10)), "ok")
        row.update(day="2020-01-01", n=i, tags=["good"], gate=i % 4 < 2,
                   id_key=i, notes="needle" if i % 5 else "other")
        (docs / f"{i:05}.json").write_text(json.dumps(row))
    for mode in ["validate", "valid-only", "invalid-only", "fused-valid-only",
                 "fused-invalid-only", "no-schema"]:
        schema_fields = fields if mode == "validate" else {
            k: v for k, v in fields.items() if k != "id_key"
        }
        collection = {"path": "docs", "auto_fts": False,
                      "fields": [] if mode == "validate" or mode.startswith("fused-") else ["gate"]}
        if mode != "no-schema":
            collection["schema"] = {"type": "object", "fields": schema_fields}
        config = root / "obj.json"
        config.write_text(json.dumps({"collections": {"docs": collection},
            "cache": str(root / f"cache-{mode}"),
            "build": {"segment_records": 256, "workers": workers}}))
        command = [binary, "--config", config, "--collection", "docs"]
        if mode == "validate":
            command += ["--validate", "--format", "json"]
        else:
            predicate = 'notes != "absent"' if mode.startswith("fused-") else 'notes = "needle"'
            command += [predicate, "--limit", "25", "--diagnostic", "--format", "ndjson"]
            if mode != "no-schema":
                command += ["--schema-mode", mode.removeprefix("fused-")]
        binaries = [binary] if baseline is None else [baseline, binary]
        samples = {path: [] for path in binaries}
        for iteration in range(8):
            for path in (binaries if iteration % 2 == 0 else reversed(binaries)):
                command[0] = path
                start = time.perf_counter_ns()
                result = subprocess.run(command, capture_output=True, text=True)
                wall = (time.perf_counter_ns() - start) / 1e6
                if result.returncode != (2 if mode == "validate" else 0):
                    raise RuntimeError(result.stderr)
                if mode == "validate":
                    row, = json.loads(result.stdout)
                    assert (row["checked"], row["valid"]) == (10000, 2500)
                    elapsed = row["elapsed_ns"] / 1e6
                    io = {k: row[k] for k in ("files_opened", "candidates_scanned")}
                else:
                    row, = (r for r in map(json.loads, result.stdout.splitlines())
                            if r["type"] == "query_done")
                    expected = {"no-schema": 8000, "valid-only": 2000, "invalid-only": 6000,
                                "fused-valid-only": 2500, "fused-invalid-only": 7500}
                    assert row["total"] == expected[mode] and row["emitted"] == 25, row
                    elapsed = float(row["elapsed_ms"])
                    io = row["io"]
                if iteration >= 1:
                    samples[path].append((wall, elapsed, io))
        for path, runs in samples.items():
            wall, elapsed, counters = zip(*runs)
            assert all(item == counters[0] for item in counters)
            print(json.dumps({"mode": mode, "binary": str(path), "workers": workers,
                              "wall_ms": statistics.median(wall), "elapsed_ms": statistics.median(elapsed),
                              **counters[0]}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--extensions", action="store_true", help="measure multiple_of and embedded JSON")
    parser.add_argument("--repeated", action="store_true", help="limit the numeric dictionary to 16 values")
    parser.add_argument("--nested-unique", action="store_true", help="also check uniqueness in the embedded JSON")
    parser.add_argument("--workers", type=int)
    parser.add_argument("--large", action="store_true", help="run 10,000-document scan and query controls")
    parser.add_argument("--baseline", type=Path, help="alternate --large runs against this binary")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="obj-schema-perf-") as directory:
        root = Path(directory)
        if args.large:
            measure_large(args.binary.resolve(), root, args.workers,
                          args.baseline.resolve() if args.baseline else None)
            raise SystemExit(0)
        extensions = args.extensions or args.nested_unique
        fixture(root, extensions, args.repeated)
        for indexed in (True, False):
            measure(args.binary.resolve(), root, indexed, extensions, args.workers, args.nested_unique)
