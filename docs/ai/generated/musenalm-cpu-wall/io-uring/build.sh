#!/usr/bin/env bash
# Build the two Linux experiment binaries and the matching query verification drivers.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
assets="$root/docs/ai/generated/musenalm-cpu-wall/io-uring"
output=${1:?usage: build.sh NEW_OUTPUT_DIRECTORY}
mkdir -- "$output"
cd "$output"
output=$PWD
mkdir src
git -C "$root" archive e07a99b4c2 Cargo.toml Cargo.lock crates | tar -x -C src
ln -s "$root/examples" src/examples

cc -DOBJ_FORCE_ASYNC="${PROFILE_FORCE_ASYNC:-0}" -std=gnu11 -O2 -Wall -Wextra -Werror -fPIC -c "$assets/open_batch.c" -o open_batch.o
ar rcs libobj_open_batch.a open_batch.o
cd src
# Initialize a disposable repository so git apply also works below another worktree.
git init -q
git apply "$assets/../driver.patch" "$assets/parity.patch"
export CARGO_PROFILE_RELEASE_DEBUG=1
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-L native=$output"
build() {
    cargo build --release --locked --offline -p obj-loader-json \
        --example profile_musenalm --example bench_musenalm_json
    cp target/release/examples/profile_musenalm "$output/$1"
    cp target/release/examples/bench_musenalm_json "$output/query-$1"
}
build baseline
git apply "$assets/open-batch.patch"
build ring
