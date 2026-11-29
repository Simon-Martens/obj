#!/bin/sh
# Build the two matched revisions with the existing untraced, canonical-path driver.
set -eu
root=$(pwd -P)
out="$root/target/batch32"
mkdir -p "$out"
export CARGO_TARGET_DIR="$out/build-target" CARGO_PROFILE_RELEASE_DEBUG=1
build() {
    revision=$1
    cap=$2
    src=$(mktemp -d "$out/src-$cap.XXXXXX")
    git -C "$root" archive "$revision" Cargo.toml Cargo.lock crates > "$src/source.tar"
    (
        cd "$src"
        tar xf source.tar
        rm source.tar
        git init -q
        ln -s "$root/examples" examples
        git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
        git apply "$root/docs/ai/generated/musenalm-open-path/canonical.patch"
        cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm \
            --features macos-ready-queue
        cp "$CARGO_TARGET_DIR/release/examples/profile_musenalm" "$out/batch-$cap"
    )
}
build 7be9d2c58a 64
build 73db4b4771 32
