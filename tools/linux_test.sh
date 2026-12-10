#!/bin/sh
# Runs inside a Linux container: builds the spike and runs it on the test recordings.
# /work = the project folder, /data = real recordings (read only).
set -eu
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
# clang: FFmpeg's Rust bindings are generated with it. libva: Linux hardware-decode interface.
apt-get install -y -qq clang libclang-dev pkg-config libva-dev >/dev/null
# Kept apart from the macOS build output so the two never overwrite each other.
export CARGO_TARGET_DIR=/work/spike/target/linux-$(uname -m)
cd /work/spike
echo "== building on $(uname -sm), $(rustc --version)"
cargo build --release 2>&1 | tail -3
out=/work/testdata/linux-$(uname -m)
mkdir -p "$out"
for f in /data/camera7_2026-10-28T23:39:59*.mcap /data/camera8_2026-10-28T23:43:40*.mcap /work/testdata/in/CUTOFF_*.mcap; do
    echo "== $(basename "$f")"
    "$CARGO_TARGET_DIR/release/spike" "$f" "$out" 2>&1
    "$CARGO_TARGET_DIR/release/ffdecode" "$f" "$out/ff" 2>&1
done
echo "== linked system libraries"
ldd "$CARGO_TARGET_DIR/release/ffdecode" | awk '{print $1}' | tr '\n' ' '
echo
ls /dev/dri 2>&1 | head -3
