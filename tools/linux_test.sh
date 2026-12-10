#!/bin/sh
# Runs inside a Linux container: builds the spike and runs it on the recordings given.
#
# Usage (inside the container): linux_test.sh FILE.mcap [FILE.mcap ...]
# Mount the project folder at /work and the recordings wherever suits; pass their paths
# as seen from inside the container. Results go to /work/testdata/linux-<arch>/.
set -eu
if [ "$#" -eq 0 ]; then
    echo "usage: linux_test.sh FILE.mcap [FILE.mcap ...]" >&2
    exit 2
fi
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
# clang: FFmpeg's Rust bindings are generated with it. libva: Linux hardware-decode interface.
# nasm: assembler for FFmpeg's x86 code (not used on ARM).
apt-get install -y -qq clang libclang-dev pkg-config libva-dev nasm >/dev/null
# Kept apart from the macOS build output so the two never overwrite each other.
export CARGO_TARGET_DIR=/work/spike/target/linux-$(uname -m)
cd /work/spike
echo "== building on $(uname -sm), $(rustc --version)"
cargo build --release 2>&1 | tail -3
out=/work/testdata/linux-$(uname -m)
mkdir -p "$out"
for f in "$@"; do
    echo "== $(basename "$f")"
    "$CARGO_TARGET_DIR/release/spike" "$f" "$out" 2>&1
    "$CARGO_TARGET_DIR/release/ffdecode" "$f" "$out/ff" 2>&1
done
echo "== linked system libraries"
ldd "$CARGO_TARGET_DIR/release/ffdecode" | awk '{print $1}' | tr '\n' ' '
echo
