#!/usr/bin/env bash
# Builds the x264 (H.264) and x265 (H.265) encoders as static libraries, so that the FFmpeg
# compiled by cargo (ffmpeg-sys-next, features build-lib-x264 / build-lib-x265) can find
# them through pkg-config. macOS and Linux, arm64 and x86_64. Windows uses a prebuilt
# FFmpeg that already has them (see the workflows).
#
# Usage: tools/build_encoders.sh PREFIX [--github-env]
#   PREFIX        where the libraries go (created if missing); sources and build folders
#                 are kept under PREFIX/src and PREFIX/build.
#   --github-env  print NAME=value lines (for $GITHUB_ENV) instead of "export" lines.
#
# Messages go to stderr; the environment variables to set before `cargo build` go to
# stdout, so this works:   eval "$(tools/build_encoders.sh /some/prefix)"
#
# Running it again skips whatever is already built at the pinned versions. Changing a
# pin below rebuilds that library.
#
# Needs: git, a C and C++ compiler, make, cmake (3.5 or newer), pkg-config or pkgconf,
# and nasm on x86_64 (without it x264 and x265 are several times slower, so this script
# stops rather than building without assembly).
set -euo pipefail

# x264 has no release tags; its stable branch is pinned by commit. x265 is pinned by tag,
# and the commit is checked too because a tag can be moved.
X264_URL=https://code.videolan.org/videolan/x264.git
X264_COMMIT=b35605ace3ddf7c1a5d67a2eb553f034aef41d55
X265_URL=https://bitbucket.org/multicoreware/x265_git.git
X265_TAG=4.1
X265_COMMIT=1d117bed4747758b51bd2c124d738527e30392cb

github_env=0
prefix=
for a in "$@"; do
    case "$a" in
        --github-env) github_env=1 ;;
        -h | --help) sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        -*) echo "unknown option $a" >&2; exit 2 ;;
        *) prefix=$a ;;
    esac
done
[ -n "$prefix" ] || { echo "usage: build_encoders.sh PREFIX [--github-env]" >&2; exit 2; }
mkdir -p "$prefix"
prefix=$(cd "$prefix" && pwd)

log() { echo "[encoders] $*" >&2; }

os=$(uname -s)
arch=$(uname -m)
case "$os" in
    Darwin) cxxlib=-lc++; jobs=$(sysctl -n hw.ncpu); hint_cmake="brew install cmake"; hint_pc="brew install pkgconf"; hint_nasm="brew install nasm" ;;
    Linux) cxxlib=-lstdc++; jobs=$(nproc); hint_cmake="apt-get install cmake"; hint_pc="apt-get install pkg-config"; hint_nasm="apt-get install nasm" ;;
    *) echo "unsupported system $os (Windows uses the prebuilt FFmpeg)" >&2; exit 1 ;;
esac

# --- what is needed -------------------------------------------------------------------
missing=
need() { command -v "$1" >/dev/null 2>&1 || missing="$missing\n  $1 (try: $2)"; }
need git "install git"
need make "install make / Xcode command line tools"
need cc "install a C compiler / Xcode command line tools"
need c++ "install a C++ compiler / Xcode command line tools"
need cmake "$hint_cmake"
if ! command -v pkg-config >/dev/null 2>&1 && ! command -v pkgconf >/dev/null 2>&1; then
    missing="$missing\n  pkg-config or pkgconf (try: $hint_pc)"
fi
case "$arch" in
    x86_64 | amd64) need nasm "$hint_nasm" ;;
esac
if [ -n "$missing" ]; then
    printf 'Missing tools:%b\n' "$missing" >&2
    exit 1
fi

export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-11.0}
src=$prefix/src
build=$prefix/build
mkdir -p "$src" "$build" "$prefix/lib/pkgconfig"

# Makes `pkg-config --libs NAME` carry everything a static link needs. FFmpeg's configure
# asks for the plain flags only, so x265's C++ runtime and the libraries x264 and x265
# themselves use (Libs.private) would be missing at link time otherwise.
fix_pc() {
    local pc=$prefix/lib/pkgconfig/$1.pc extra=$2 priv
    priv=$(sed -n 's/^Libs.private:[ ]*//p' "$pc" | head -1)
    awk -v add="$priv $extra" '
        /^Libs:/ {
            n = split($0, have, " "); out = $0
            m = split(add, want, " ")
            for (i = 1; i <= m; i++) {
                found = 0
                for (j = 1; j <= n; j++) if (have[j] == want[i]) found = 1
                if (!found) { out = out " " want[i]; n++; have[n] = want[i] }
            }
            print out; next
        }
        { print }' "$pc" >"$pc.tmp"
    mv "$pc.tmp" "$pc"
}

# Fetches one commit (no history) into DIR and checks it out.
fetch_commit() { # url commit dir
    local url=$1 commit=$2 dir=$3
    if [ ! -d "$dir/.git" ]; then
        rm -rf "$dir"
        git init -q "$dir"
        git -C "$dir" remote add origin "$url"
    fi
    git -C "$dir" cat-file -e "$commit^{commit}" 2>/dev/null || git -C "$dir" fetch -q --depth 1 origin "$commit"
    git -C "$dir" -c advice.detachedHead=false checkout -q "$commit"
}

# --- x264 -----------------------------------------------------------------------------
stamp264=$prefix/.built-x264-$X264_COMMIT
if [ -f "$stamp264" ] && [ -f "$prefix/lib/libx264.a" ]; then
    log "x264 $X264_COMMIT already built"
else
    log "x264 $X264_COMMIT: fetching"
    fetch_commit "$X264_URL" "$X264_COMMIT" "$src/x264"
    log "x264: building (static, no command line tool)"
    rm -rf "$build/x264"
    mkdir -p "$build/x264"
    # Built outside the source folder so a second run starts clean.
    (cd "$build/x264" && "$src/x264/configure" --prefix="$prefix" --libdir="$prefix/lib" \
        --enable-static --enable-pic --disable-cli >configure.log 2>&1 \
        && make -j"$jobs" >make.log 2>&1 && make install >install.log 2>&1) \
        || { echo "x264 failed; the end of its logs:" >&2; tail -n 40 "$build"/x264/*.log >&2; exit 1; }
    fix_pc x264 ""
    rm -f "$prefix"/.built-x264-*
    touch "$stamp264"
fi

# --- x265 -----------------------------------------------------------------------------
# Keyed by commit as well as tag, so pinning another commit rebuilds.
stamp265=$prefix/.built-x265-$X265_TAG-$X265_COMMIT
if [ -f "$stamp265" ] && [ -f "$prefix/lib/libx265.a" ]; then
    log "x265 $X265_TAG already built"
else
    log "x265 $X265_TAG: fetching"
    if [ ! -d "$src/x265/.git" ]; then
        rm -rf "$src/x265"
        git init -q "$src/x265"
        git -C "$src/x265" remote add origin "$X265_URL"
    fi
    git -C "$src/x265" fetch -q --depth 1 origin "refs/tags/$X265_TAG:refs/tags/$X265_TAG"
    git -C "$src/x265" -c advice.detachedHead=false checkout -q "$X265_TAG"
    if [ -n "$X265_COMMIT" ] && [ "$(git -C "$src/x265" rev-parse HEAD)" != "$X265_COMMIT" ]; then
        echo "x265 tag $X265_TAG points to $(git -C "$src/x265" rev-parse HEAD), expected $X265_COMMIT" >&2
        exit 1
    fi
    # x265 4.1 sets two CMake policies to their old behaviour, which CMake 4 refuses. With
    # the new behaviour CMake calls Apple's compiler AppleClang, so x265's check for Clang
    # is widened to keep treating it as Clang. Safe to repeat on an already changed file.
    sed -i.orig \
        -e '/cmake_policy(SET CMP0025 OLD)/d' \
        -e '/cmake_policy(SET CMP0054 OLD)/d' \
        -e 's/${CMAKE_CXX_COMPILER_ID} STREQUAL "Clang"/${CMAKE_CXX_COMPILER_ID} MATCHES "Clang"/' \
        "$src/x265/source/CMakeLists.txt"
    log "x265: building (static, 8-bit only, no command line tool)"
    rm -rf "$build/x265"
    # 8-bit only: the source video is 8-bit H.264, and the 10- and 12-bit builds would
    # triple the build time. CMAKE_POLICY_VERSION_MINIMUM lets CMake 4 read x265's old
    # CMakeLists (it asks for CMake 2.8).
    (cmake -S "$src/x265/source" -B "$build/x265" \
        -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_INSTALL_LIBDIR=lib \
        -DCMAKE_BUILD_TYPE=Release -DENABLE_SHARED=OFF -DENABLE_CLI=OFF \
        -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
        >"$build/x265.configure.log" 2>&1 \
        && cmake --build "$build/x265" -j "$jobs" >"$build/x265.make.log" 2>&1 \
        && cmake --install "$build/x265" >"$build/x265.install.log" 2>&1) \
        || { echo "x265 failed; the end of its logs:" >&2; tail -n 40 "$build"/x265.*.log >&2; exit 1; }
    fix_pc x265 "$cxxlib"
    rm -f "$prefix"/.built-x265-*
    touch "$stamp265"
fi

# Sources and build folders are only needed while building; dropping them keeps a cached
# prefix small.
rm -rf "$src" "$build"

# --- what to export ---------------------------------------------------------------------
log "done: $prefix"
# PKG_CONFIG_ALLOW_SYSTEM_*: a pkgconf installed into this same prefix would treat its
# include and lib folders as system folders and drop the -I and -L flags FFmpeg needs.
# Harmless with a pkg-config that lives elsewhere.
vars=(
    "PKG_CONFIG_PATH=$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    "PKG_CONFIG_ALLOW_SYSTEM_CFLAGS=1"
    "PKG_CONFIG_ALLOW_SYSTEM_LIBS=1"
)
for v in "${vars[@]}"; do
    if [ "$github_env" = 1 ]; then echo "$v"; else echo "export ${v%%=*}='${v#*=}'"; fi
done
