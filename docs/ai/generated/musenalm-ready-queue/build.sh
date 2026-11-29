#!/bin/sh
# Build all variants in isolated source snapshots with the same canonical Musenalm fixture.
set -eu
root=$(pwd -P)
output="$root/target/comparison"
mkdir -p "$output"
scratch=$(mktemp -d "$output/sources.XXXXXX")
export CARGO_TARGET_DIR="$output/build-target" CARGO_PROFILE_RELEASE_DEBUG=1
experiment="$root/docs/ai/generated/musenalm-ready-queue"
build() {
    name=$1
    shift
    cargo build --release --locked --offline -p obj-loader-json --example profile_musenalm "$@"
    cp "$CARGO_TARGET_DIR/release/examples/profile_musenalm" "$output/$name"
}
for revision in 5e9a52a780 ce189675ac 1f7d49ee0f; do
    tree="$scratch/$revision"
    mkdir "$tree"
    git -C "$root" archive "$revision" Cargo.toml Cargo.lock crates > "$scratch/source.tar"
    tar -xf "$scratch/source.tar" -C "$tree"
    cd "$tree"
    git init --quiet
    ln -s "$root/examples" examples
    git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
    git apply "$root/docs/ai/generated/musenalm-open-path/canonical.patch"
    case "$revision" in
        5e9a52a780) build original ;;
        ce189675ac) build read-ahead --features obj-core/four-batch-readers ;;
        1f7d49ee0f)
            feature=macos-ready-queue
            build shared --features "$feature"
            git apply "$experiment/assigned.patch"
            build assigned --features "$feature"
            git apply -R "$experiment/assigned.patch"
            git apply "$experiment/queue-probe.patch"
            cat "$experiment/probe.rs.inc" >> crates/core/src/profile_probe.rs
            sed -i.bak 's/"build_ns":times/"queue":[profile_probe::BATCHES.load(std::sync::atomic::Ordering::Relaxed),profile_probe::EMPTY.load(std::sync::atomic::Ordering::Relaxed),profile_probe::ELSEWHERE.load(std::sync::atomic::Ordering::Relaxed),profile_probe::CROSS.load(std::sync::atomic::Ordering::Relaxed)],"build_ns":times/' crates/loader-json/examples/profile_musenalm.rs
            build shared-probe --features "$feature"
            # The probe adds a lane id in the context of the one-line queue routing change.
            sed -i.bak '/let shared = Arc::new(Ready::new());/d;s/let queue = shared.clone();/let queue = Arc::new(Ready::new());/' crates/core/src/ingestion/files/ready_queue/mod.rs
            build assigned-probe --features "$feature"
            ;;
    esac
    cd "$root"
done
rm "$scratch/source.tar"
