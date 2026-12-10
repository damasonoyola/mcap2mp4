#!/bin/sh
# Runs inside a Linux container: builds mcap2mp4, runs its tests and converts the
# recordings given.
#
# Usage (inside the container): linux_test.sh FILE.mcap [FILE.mcap ...]
# Mount the project folder at /work and the recordings wherever suits; pass their paths
# as seen from inside the container. Results go to /work/testdata/linux-<arch>/:
# a frame listing per recording (compare with reference_dump.py) and the MP4s
# (check with check_mp4.py).
set -eu
if [ "$#" -eq 0 ]; then
    echo "usage: linux_test.sh FILE.mcap [FILE.mcap ...]" >&2
    exit 2
fi
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
# clang: FFmpeg's Rust bindings are generated with it. nasm: assembler for FFmpeg's x86
# code (not used on ARM). The rest is what the window (Tauri, WebKitGTK) builds against.
apt-get install -y -qq clang libclang-dev pkg-config nasm \
    libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev librsvg2-dev >/dev/null
# Kept apart from the macOS build output so the two never overwrite each other.
export CARGO_TARGET_DIR=/work/target/linux-$(uname -m)
cd /work
echo "== building on $(uname -sm), $(rustc --version)"
cargo build --release 2>&1 | tail -1
cargo test --release 2>&1 | grep -E "^test result" | head -1
bin="$CARGO_TARGET_DIR/release/mcap2mp4"
out=/work/testdata/linux-$(uname -m)
rm -rf "$out"
mkdir -p "$out"
for f in "$@"; do
    "$bin" frames "$f" > "$out/$(basename "$f").frames.txt"
done
"$bin" convert --separate -o "$out" "$@"
echo "== system libraries the program needs"
ldd "$bin" | awk '{print $1}' | tr '\n' ' '
echo
