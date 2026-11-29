#!/bin/sh
# Use a clean experiment checkout. Each profile build embeds its fixture root.
set -eu
export CARGO_PROFILE_RELEASE_DEBUG=1
driver=docs/ai/generated/musenalm-cpu-wall/driver.patch
canonical=docs/ai/generated/musenalm-open-path/canonical.patch
timers=docs/ai/generated/musenalm-open-limit/timers.patch
mkdir -p target/comparison
build_pair() {
    cargo build --release --locked --offline --target-dir target -p obj-loader-json \
        --example profile_musenalm
    cp target/release/examples/profile_musenalm "target/comparison/baseline$1"
    cargo build --release --locked --offline --target-dir target -p obj-loader-json \
        --example profile_musenalm --features obj-core/macos-limit-opens
    cp target/release/examples/profile_musenalm "target/comparison/four$1"
}
git apply "$driver"
git apply "$canonical"
build_pair ''
git apply "$timers"
build_pair '-traced'
git apply -R "$timers"
git apply -R "$canonical"
git apply -R "$driver"
