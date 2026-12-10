#!/bin/sh
# Runs inside a Linux container: builds the x264 and x265 encoders (tools/build_encoders.sh),
# builds mcap2mp4, runs its tests, shows that FFmpeg got the GPL encoders and links them
# statically, and converts the recordings given (if any).
#
# Usage (inside the container): linux_test.sh [FILE.mcap ...]
# Mount the project folder at /work and the recordings wherever suits; pass their paths
# as seen from inside the container. Results go to /work/testdata/linux-<arch>/:
# a frame listing per recording (compare with reference_dump.py) and the MP4s
# (check with check_mp4.py).
set -eu
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
# clang: FFmpeg's Rust bindings are generated with it. nasm: assembler for the x86 code of
# FFmpeg, x264 and x265 (not used on ARM). cmake: builds x265. git: fetches x264 and x265.
# The rest is what the window (Tauri, WebKitGTK) builds against.
apt-get install -y -qq clang libclang-dev cmake git pkg-config nasm \
    libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev librsvg2-dev >/dev/null
# Kept apart from the macOS build output so the two never overwrite each other.
export CARGO_TARGET_DIR=/work/target/linux-$(uname -m)
cd /work
echo "== x264 and x265 on $(uname -sm)"
eval "$(tools/build_encoders.sh /work/target/encoders-linux-$(uname -m))"
echo "== building, $(rustc --version)"
cargo build --release 2>&1 | tail -1
cargo test --release 2>&1 | grep -E "^test result" | head -1
bin="$CARGO_TARGET_DIR/release/mcap2mp4"
echo "== FFmpeg configuration"
cfg=$(find "$CARGO_TARGET_DIR/release/build" -name config.h -path "*ffmpeg-sys-next*" | head -1)
echo "$cfg"
grep -hE "^#define (CONFIG_GPL|CONFIG_LIBX26[45]|CONFIG_LIBX26[45]_ENCODER) " "$cfg" "$(dirname "$cfg")/config_components.h"
echo "== libx264 / libx265 as shared libraries (must be none)"
ldd "$bin" | grep -E "x26[45]" || echo none
[ "$#" -gt 0 ] || exit 0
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
