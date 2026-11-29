#!/bin/sh
set -eu
root=$(pwd -P)
out="$root/target/amazon-ready-queue"
mkdir -p "$out"
export CARGO_TARGET_DIR="$out/build-target" CARGO_PROFILE_RELEASE_DEBUG=1
build() {
    revision=$1
    name=$2
    shift 2
    src=$(mktemp -d "$out/src-$name.XXXXXX")
    git archive "$revision" Cargo.toml Cargo.lock crates > "$src/source.tar"
    (
        cd "$src"
        tar xf source.tar
        rm source.tar
        git init -q
        git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
        cp "$root/docs/ai/generated/amazon-ready-queue/profile_amazon.rs" crates/loader-json/examples/
        cargo build --release --locked --offline -p obj-loader-json --example profile_amazon "$@"
        cp "$CARGO_TARGET_DIR/release/examples/profile_amazon" "$out/$name"
    )
}
build 5e9a52a780 main
build fa9b0f6813 ready64 --features macos-ready-queue
