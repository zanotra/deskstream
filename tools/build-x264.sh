#!/usr/bin/env bash
# Cargo gives each target and profile a private output directory.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source-path=tools
. "$here/toolchain.env"
cd "${OUT_DIR:?}"
archive="x264-$X264_REV.tar.gz"
if [[ ! -f "$archive" ]]; then
    curl -fsSL --retry 3 "$X264_URL" -o "$archive.part"
    mv "$archive.part" "$archive"
fi
printf '%s  %s\n' "$X264_SHA256" "$archive" | shasum -a 256 -c - || {
    rm "$archive"
    exit 1
}

# Start from verified sources when the build flags, SDK or revision change.
build=$(mktemp -d "$OUT_DIR/x264.XXXXXXXX")
trap 'rm -rf "$build"' EXIT
tar -xzf "$archive" -C "$build" --strip-components=1
cd "$build"
export MACOSX_DEPLOYMENT_TARGET=14.2
if [[ "$HOST" != "$TARGET" ]]; then
    # tools/cross.sh supplies Zig and the pinned Apple SDK.
    export CC="zig cc -target aarch64-macos.$MACOSX_DEPLOYMENT_TARGET -isysroot $SDKROOT -isystem $SDKROOT/usr/include -L$SDKROOT/usr/lib"
    export AR="zig ar" RANLIB="zig ranlib"
fi
./configure --host="$TARGET" --enable-static --enable-pic --disable-cli \
    --disable-opencl --bit-depth=8 --chroma-format=420
make -j"${NUM_JOBS:-2}" libx264.a
cp x264.h x264_config.h libx264.a "$OUT_DIR/"
