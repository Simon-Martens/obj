#!/bin/sh
# Run from the integration worktree on the M5, with the fixture checkout as argument.
set -eu
root=$(pwd -P)
fixtures=$(cd "$1" && pwd -P)
out="${OBJ_PROFILE_OUT:-$root/target/live-compare}"
bench="$root/docs/ai/generated/live-file-publication"
mkdir -p "$out"
for name in main live; do
    revision=5e9a52a780
    flags=''
    if [ "$name" = live ]; then revision=${OBJ_PROFILE_REV:-HEAD}; flags='--cfg live'; fi
    src=$(mktemp -d "$out/$name.XXXXXX")
    git archive "$revision" Cargo.toml Cargo.lock crates | tar -xf - -C "$src"
    ln -s "$fixtures" "$src/examples"
    cp "$bench/profile.rs" "$src/crates/loader-json/examples/profile.rs"
    (cd "$src" && CARGO_TARGET_DIR="$out/build-$name" RUSTFLAGS="$flags --check-cfg=cfg(live)" cargo build --release --offline --locked -p obj-loader-json --example profile)
    cp "$out/build-$name/release/examples/profile" "$out/$name"
done
for fixture in musenalm amazon; do
    arg=musenalm
    if [ "$fixture" = amazon ]; then arg="$fixtures/amazon-reviews-2023/data/reviews"; fi
    for pair in warmup 1 2 3 4; do
        order='main live'
        case $pair in warmup|2|4) order='live main';; esac
        for name in $order; do
            /usr/bin/time -l "$out/$name" "$arg" > "$out/$fixture-$pair-$name.json" 2>"$out/$fixture-$pair-$name.time"
        done
    done
done
