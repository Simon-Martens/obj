#!/bin/sh
# Run at the root of the read-ahead checkout. Build the two revisions in isolated trees.
set -eu
root=$(pwd -P)
experiment="$root/docs/ai/generated/musenalm-read-ahead"
output="$root/target/comparison"
mkdir -p "$output"
export CARGO_PROFILE_RELEASE_DEBUG=1
export CARGO_TARGET_DIR="$output/rebuild-target"
# The driver embeds CARGO_MANIFEST_DIR. Keep the fixture links alive for reruns.
scratch=$(mktemp -d "$output/sources.XXXXXX")
for version in baseline ahead; do
    revision=HEAD
    if [ "$version" = baseline ]; then revision=5e9a52a780; fi
    tree="$scratch/$version"
    mkdir "$tree"
    git -C "$root" archive "$revision" Cargo.toml Cargo.lock crates > "$scratch/sources.tar"
    tar -xf "$scratch/sources.tar" -C "$tree"
    ln -s "$root/examples" "$tree/examples"
    cd "$tree"
    git init --quiet
    git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
    git apply "$root/docs/ai/generated/musenalm-open-path/canonical.patch"
    build() {
        name=$1
        shift
        cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm "$@"
        cp "$CARGO_TARGET_DIR/release/examples/profile_musenalm" "$output/$name"
    }
    build "$version"
    if [ "$version" = ahead ]; then
        build four --features obj-core/four-batch-readers
        git apply "$experiment/readiness.patch"
        build ahead-probe
        build four-probe --features obj-core/four-batch-readers
    fi
    cd "$root"
done
rm "$scratch/sources.tar"
