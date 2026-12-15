#!/usr/bin/env bash
# Builds the FFmpeg the Windows client decodes with: avcodec and avutil as DLLs, with the HEVC and
# H.264 decoders and their D3D11VA hardware acceleration and nothing else, under the LGPL. The
# patches in tools/ffmpeg/ apply first. cross.sh runs this with the Windows cross toolchain set
# up, and builds again only when the source, the patches, the toolchain or this script change.
#
# Usage: build-ffmpeg.sh <FFmpeg source> <output directory>
#   The output holds bin/ (the DLLs), include/ and a stamp naming what it was built from.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fail() {
	echo "build-ffmpeg: $*" >&2
	exit 1
}

[ $# -eq 2 ] || {
	echo "usage: $(basename "$0") <FFmpeg source> <output directory>" >&2
	exit 2
}
source="$(cd "$1" && pwd)"
out="$2"
[ -n "${XWIN_CACHE_DIR:-}" ] || fail "run through cross.sh, which sets up the Windows toolchain"
xwin="$XWIN_CACHE_DIR/xwin"

stamp="$(
	{
		sha256sum "$here/build-ffmpeg.sh" "$here"/ffmpeg/*.patch | cut -d' ' -f1
		echo "$source" "$(clang-cl --version | head -n1)"
	} | sha256sum | cut -d' ' -f1
)"
if [ "$(cat "$out/stamp" 2>/dev/null)" = "$stamp" ]; then
	exit 0
fi

echo "build-ffmpeg: building FFmpeg into $out"
rm -rf "$out"
mkdir -p "$(dirname "$out")"
work="$(mktemp -d "$(dirname "$out")/.ffmpeg.XXXXXX")"
trap 'rm -rf "$work"' EXIT
cp -a "$source" "$work/src"
for patch in "$here"/ffmpeg/*.patch; do
	patch -s -p1 -d "$work/src" <"$patch" || fail "$patch does not apply to $source"
done

mkdir "$work/build"
cd "$work/build"
# clang-cl targets the MSVC ABI, so the DLLs share the client's C runtime conventions. They link
# the C runtime statically, as the client does, since a clean Windows lacks the Visual C++
# redistributable. The decoding runs on the GPU, so the CPU's assembly paths are left out and
# nasm is not needed.
"$work/src/configure" \
	--prefix="$work/install" \
	--target-os=win64 --arch=x86_64 --toolchain=msvc --enable-cross-compile \
	--cc=clang-cl --cxx=clang-cl --ld=lld-link --ar=llvm-lib --nm=llvm-nm --host-cc=cc \
	--extra-cflags="--target=x86_64-pc-windows-msvc -MT /imsvc $xwin/crt/include /imsvc $xwin/sdk/include/ucrt /imsvc $xwin/sdk/include/um /imsvc $xwin/sdk/include/shared" \
	--extra-ldflags="-libpath:$xwin/crt/lib/x86_64 -libpath:$xwin/sdk/lib/um/x86_64 -libpath:$xwin/sdk/lib/ucrt/x86_64" \
	--disable-everything --disable-autodetect --disable-programs --disable-doc --disable-network \
	--disable-avdevice --disable-avformat --disable-avfilter --disable-swscale --disable-swresample \
	--disable-x86asm --disable-debug --enable-shared --disable-static \
	--enable-d3d11va --enable-decoder=hevc,h264 \
	--enable-hwaccel=hevc_d3d11va,hevc_d3d11va2,h264_d3d11va,h264_d3d11va2 \
	>configure.log 2>&1 || {
	tail -n 40 configure.log >&2
	fail "configure failed; the log is above"
}
# The DLLs' export lists are made by a script that runs lib.exe and dumpbin.exe under MSVC;
# llvm-ar and llvm-nm do the same work here.
sed -i 's|^SLIB_CREATE_DEF_CMD=LDFLAGS=|SLIB_CREATE_DEF_CMD=AR="llvm-ar" NM="llvm-nm" LDFLAGS=|' ffbuild/config.mak
make -j"$(nproc)" >make.log 2>&1 && make install >>make.log 2>&1 || {
	tail -n 40 make.log >&2
	fail "make failed; the log is above"
}
grep -q '^License: LGPL' configure.log || fail "configure did not settle on the LGPL"

mkdir -p "$work/out"
mv "$work/install/bin" "$work/install/include" "$work/out/"
cp "$work/src/COPYING.LGPLv2.1" "$work/out/"
echo "$stamp" >"$work/out/stamp"
mv -T "$work/out" "$out"
