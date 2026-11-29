#!/bin/sh
set -eu
root=$(pwd -P)
out="$root/target/per-file"
mkdir -p "$out"
src=$(mktemp -d "$out/src.XXXXXX")
git archive f6698e00aa Cargo.toml Cargo.lock crates > "$src/source.tar"
(cd "$src" && tar xf source.tar && rm source.tar)
cd "$src"
git init -q
ln -s "$root/examples" examples
git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
git apply "$root/docs/ai/generated/musenalm-open-path/canonical.patch"
export CARGO_TARGET_DIR="$out/build-target" CARGO_PROFILE_RELEASE_DEBUG=1
build() {
    variant=$1
    shift
    cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm "$@"
    cp "$CARGO_TARGET_DIR/release/examples/profile_musenalm" "$out/$variant"
}
build original
build batched --features macos-ready-queue
build file --features macos-per-file-handoff
# Keep direct reader publication and restore only the batched input range.
git apply "$root/docs/ai/generated/musenalm-per-file/direct-batch.patch"
build direct-batch --features macos-per-file-handoff
