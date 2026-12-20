#!/usr/bin/env bash
# Builds the FFmpeg the Windows client decodes with and the Windows host encodes with: avcodec and
# avutil as DLLs, with the HEVC and H.264 decoders on D3D11VA and NVIDIA's HEVC and H.264 encoders
# (NVENC, which loads from the driver at run time) and nothing else, under the LGPL. The patches in
# tools/ffmpeg/ apply first. cross.sh runs this with the Windows cross toolchain set
# up, and builds again only when the source, the patches, the toolchain or this script change.
#
# Usage: build-ffmpeg.sh <FFmpeg source> <nv-codec-headers> <output directory>
#   The output holds bin/ (the DLLs), include/ and a stamp naming what it was built from.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

fail() {
	echo "build-ffmpeg: $*" >&2
	exit 1
}

[ $# -eq 3 ] || {
	echo "usage: $(basename "$0") <FFmpeg source> <nv-codec-headers> <output directory>" >&2
	exit 2
}
source="$(cd "$1" && pwd)"
nvenc="$(cd "$2" && pwd)"
out="$3"
[ -n "${XWIN_CACHE_DIR:-}" ] || fail "run through cross.sh, which sets up the Windows toolchain"
xwin="$XWIN_CACHE_DIR/xwin"

stamp="$(
	{
		sha256sum "$here/build-ffmpeg.sh" "$here"/ffmpeg/*.patch | cut -d' ' -f1
		echo "$source" "$nvenc" "$(clang-cl --version | head -n1)"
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

# configure finds the NVENC headers through pkg-config; their own Makefile would only copy them.
mkdir -p "$work/pkgconfig" "$work/build"
sed "s|@@PREFIX@@|$nvenc|" "$nvenc/ffnvcodec.pc.in" >"$work/pkgconfig/ffnvcodec.pc"
export PKG_CONFIG_PATH="$work/pkgconfig" PKG_CONFIG_LIBDIR="$work/pkgconfig"
cd "$work/build"
# clang-cl targets the MSVC ABI, so the DLLs share the client's C runtime conventions. They link
# the C runtime statically, as the client does, since a clean Windows lacks the Visual C++
# redistributable. The decoding runs on the GPU, so the CPU's assembly paths are left out and
# nasm is not needed.
"$work/src/configure" \
	--enable-small \
	--prefix="$work/install" \
	--target-os=win64 --arch=x86_64 --toolchain=msvc --enable-cross-compile \
	--cc=clang-cl --cxx=clang-cl --ld=lld-link --ar=llvm-lib --nm=llvm-nm --host-cc=cc \
	--extra-cflags="--target=x86_64-pc-windows-msvc -MT -Os /imsvc $xwin/crt/include /imsvc $xwin/sdk/include/ucrt /imsvc $xwin/sdk/include/um /imsvc $xwin/sdk/include/shared" \
	--extra-ldflags="-opt:ref -opt:icf -libpath:$xwin/crt/lib/x86_64 -libpath:$xwin/sdk/lib/um/x86_64 -libpath:$xwin/sdk/lib/ucrt/x86_64" \
	--disable-everything --disable-autodetect --disable-programs --disable-doc --disable-network \
	--disable-avdevice --disable-avformat --disable-avfilter --disable-swscale --disable-swresample \
	--disable-x86asm --disable-debug --enable-shared --disable-static \
	--enable-d3d11va --enable-decoder=hevc,h264 \
	--enable-ffnvcodec --enable-nvenc --enable-encoder=hevc_nvenc,h264_nvenc \
	--enable-hwaccel=hevc_d3d11va,hevc_d3d11va2,h264_d3d11va,h264_d3d11va2 \
	>configure.log 2>&1 || {
	tail -n 40 configure.log >&2
	fail "configure failed; the log is above"
}
grep -q '^#define CONFIG_HEVC_NVENC_ENCODER 1' config_components.h || {
	grep -n -B2 -A12 'ffnvcodec' configure.log | tail -n 60 >&2
	fail "configure left out the NVENC encoders; its checks are above"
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
# avcodec compiles in the MIT-licensed NVENC headers (through dynlink_loader.h, which includes
# them all), and each header's notice, its first comment, has to travel with it.
license="$work/out/nv-codec-headers-LICENSE"
for header in "$nvenc"/include/ffnvcodec/*.h; do
	notice="$(sed -n '2,/^ \*\/$/p' "$header" | sed -e '$d' -e 's/^ \* \{0,1\}//')"
	grep -q '^The above copyright notice and this permission notice shall be$' <<<"$notice" ||
		fail "$header does not start with the MIT notice this build ships"
	printf '%s\n\n%s\n\n' "ffnvcodec/$(basename "$header")" "$notice" >>"$license"
done
echo "$stamp" >"$work/out/stamp"
mv -T "$work/out" "$out"
