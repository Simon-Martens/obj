#!/bin/sh
set -eu
root=$(pwd -P)
out="$root/target/bulk-bench"
mkdir -p "$out"
export CARGO_TARGET_DIR="$out/build-target" CARGO_PROFILE_RELEASE_DEBUG=1
build() {
    revision=$1
    name=$2
    src=$(mktemp -d "$out/src-$name.XXXXXX")
    git archive "$revision" Cargo.toml Cargo.lock crates > "$src/source.tar"
    (
        cd "$src"
        tar xf source.tar
        rm source.tar
        git init -q
        git apply "$root/docs/ai/generated/musenalm-cpu-wall/driver.patch"
        git apply "$root/docs/ai/generated/macos-bulk-discovery/timer.patch"
        # The benchmark must actually use the native scanner on this volume.
        if [ "$name" != main ]; then
            python3 - <<'PY'
from pathlib import Path
p = Path("crates/loader-json/src/discovery.rs")
s = p.read_text()
needle = "Err((_, e)) if e.kind() == io::ErrorKind::Unsupported => {}"
assert s.count(needle) == 1
p.write_text(s.replace(needle, needle.replace("=> {}", '=> { assert!(std::env::var_os("REQUIRE_BULK").is_none(), "unexpected portable fallback"); }')))
PY
        fi
        cp "$root/docs/ai/generated/macos-bulk-discovery/profile_bulk.rs" crates/loader-json/examples/
        set --
        if [ "$name" = bulk-final ]; then
            set -- --features macos-bulk-discovery
        fi
        cargo build "$@" --release --locked --offline -p obj-loader-json --example profile_bulk
        cp "$CARGO_TARGET_DIR/release/examples/profile_bulk" "$out/$name"
    )
}
if [ "$#" = 0 ]; then
    build 5e9a52a780 main
    build 07b3053a1f bulk
else
    build "$1" bulk-final
fi
