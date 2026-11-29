#!/bin/sh
# Run in a clean, disposable measurement checkout with the examples symlink in place.
set -eu
old=docs/ai/generated/musenalm-cpu-wall
experiment=docs/ai/generated/musenalm-open-path
binaries=target/comparison
mkdir -p "$binaries"
export CARGO_PROFILE_RELEASE_DEBUG=1

build() {
    cargo build --release --locked --offline --target-dir target -p obj-loader-json \
        --example profile_musenalm
    cp target/release/examples/profile_musenalm "$binaries/$1"
}

git apply "$old/driver.patch"
for variant in original canonical openat; do
    if [ "$variant" != original ]; then
        git apply "$experiment/$variant.patch"
    fi
    build "$variant"
    # The timer hunk contains the child-open call as a context line.
    timers="$old/timers.patch"
    if [ "$variant" = openat ]; then
        timers="$binaries/openat-timers.patch"
        sed 's/File::open(/sources.open_child(/' "$old/timers.patch" > "$timers"
    fi
    git apply "$timers"
    build "$variant-traced"
    git apply -R "$timers"
    if [ "$variant" != original ]; then
        git apply -R "$experiment/$variant.patch"
    fi
done
git apply -R "$old/driver.patch"
