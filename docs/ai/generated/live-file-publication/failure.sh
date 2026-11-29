#!/bin/sh
set -eu
out=$(cd "$1" && pwd -P)
bench=$(pwd -P)/docs/ai/generated/live-file-publication
python3 - "$out/late.jsonl" <<'PY'
import json, sys
with open(sys.argv[1], "w") as f:
    for i in range(8193):
        print(json.dumps({"id":str(i),"text":"fixture"}), file=f)
    f.write('{"BROKEN":')
PY
for name in main live; do
    flags=''
    if [ "$name" = live ]; then flags='--cfg live'; fi
    for src in "$out/$name".*; do test -d "$src" && break; done
    cp "$bench/late_failure.rs" "$src/crates/loader-json/examples/"
    (cd "$src" && CARGO_TARGET_DIR="$out/build-$name" RUSTFLAGS="$flags --check-cfg=cfg(live)" cargo build --release --locked --offline -p obj-loader-json --example late_failure)
done
for pair in warmup 1 2 3 4; do
    order='main live'
    case $pair in warmup|2|4) order='live main';; esac
    for name in $order; do
        /usr/bin/time -l "$out/build-$name/release/examples/late_failure" "$out/late.jsonl" > "$out/late-$pair-$name.json" 2>"$out/late-$pair-$name.time"
    done
done
