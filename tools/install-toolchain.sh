#!/usr/bin/env bash
# Installs the cross toolchain toolchain.env pins into <dir>, each piece in a directory named by
# its version, and refuses any download whose SHA-256 is not the pinned one. A piece already there
# is kept, so a second run costs only its check, and cross.sh runs this before every build.
#
# Usage: install-toolchain.sh <dir> [piece…]
#   pieces: zig cargo-zigbuild cargo-xwin macos-sdk xwin ffmpeg nv-codec-headers; all when none is named
#
# Several jobs may run this at once: each piece is unpacked into a staging directory beside its
# destination and renamed into place, so a job sees a piece whole or not at all.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source-path=SCRIPTDIR source=toolchain.env
. "$here/toolchain.env"

fail() {
	echo "install-toolchain: $*" >&2
	exit 1
}

[ $# -ge 1 ] || {
	echo "usage: $(basename "$0") <dir> [piece…]" >&2
	exit 2
}
[ "$(uname -s)-$(uname -m)" = "Linux-x86_64" ] ||
	fail "the toolchain is pinned for Linux x86_64, not $(uname -s)-$(uname -m)"

mkdir -p "$1"
dir="$(cd "$1" && pwd)"
shift
PIECES=(zig cargo-zigbuild cargo-xwin macos-sdk xwin ffmpeg nv-codec-headers)
wanted=("$@")
[ ${#wanted[@]} -gt 0 ] || wanted=("${PIECES[@]}")
for piece in "${wanted[@]}"; do
	[[ " ${PIECES[*]} " == *" $piece "* ]] || fail "$piece is not a piece of the toolchain: ${PIECES[*]}"
done

# wants <piece>: whether this run installs it.
wants() {
	[[ " ${wanted[*]} " == *" $1 "* ]]
}

# tree_digest <dir> [file to leave out]: one SHA-256 over every file's path and bytes, which files
# are executable, and where every link points, so a change anywhere in the tree changes it.
tree_digest() {
	local -a skip=()
	[ -z "${2:-}" ] || skip=(! -path "$2")
	(
		cd "$1"
		{
			find . -type l -printf 'link %p %l\n'
			find . -type f -perm /111 -printf 'exec %p\n'
			find . -type f "${skip[@]}" -print0 | xargs -0 -r sha256sum
		} | LC_ALL=C sort | sha256sum | cut -d' ' -f1
	)
}

# verified <dir> <pinned digest> [file to leave out]
verified() {
	local actual
	actual="$(tree_digest "$1" "${3:-}")" || fail "could not read $1 to hash it"
	[ "$actual" = "$2" ] ||
		fail "$1 hashes to $actual, not the pinned $2. Either it changed after it was installed," \
			"and it must be removed and installed again, or toolchain.env names a new version" \
			"whose digest has not been pinned yet, which is this one if the download checked out."
}

# install <name> <url> <sha256> <tree digest> <tar options> <check> <check's arguments…>
# The check is given the unpacked copy first and runs before it is renamed into place, so a piece
# that does not answer as pinned never lands where build.sh would use it.
install() {
	local name="$1" url="$2" sha256="$3" tree="$4" check="$6" dest="$dir/$1" actual
	local -a unpack
	read -ra unpack <<<"$5"
	shift 6
	if [ ! -d "$dest" ]; then
		stage="$(mktemp -d "$dir/.$name.XXXXXX")"
		trap 'rm -rf "$stage"' EXIT
		echo "install-toolchain: $name from $url"
		# Without --retry-all-errors curl gives up at once on a refused or broken connection. The waits
		# double from a second, so this rides out a few minutes of a site being down.
		curl -fL --no-progress-meter --connect-timeout 20 --retry 8 --retry-all-errors --retry-max-time 300 \
			-o "$stage/archive" "$url" || fail "downloading $url failed"
		actual="$(sha256sum "$stage/archive" | cut -d' ' -f1)"
		[ "$actual" = "$sha256" ] || fail "$url has SHA-256 $actual, not the pinned $sha256"
		mkdir "$stage/root"
		tar -xf "$stage/archive" -C "$stage/root" "${unpack[@]}" ||
			fail "unpacking $url into $stage/root failed"
		"$check" "$stage/root" "$@" || fail "$name unpacked from $url does not answer as pinned"
		# mv -T refuses a destination that exists, which is how a lost race shows itself.
		mv -T "$stage/root" "$dest" 2>/dev/null || [ -d "$dest" ] ||
			fail "could not move $stage/root to $dest"
		rm -rf "$stage"
		trap - EXIT
	fi
	verified "$dest" "$tree"
}

# answers <root> <expected> <binary in the root> <arguments…>
answers() {
	local root="$1" expected="$2" binary="$3"
	shift 3
	local actual
	actual="$("$root/$binary" "$@" 2>&1)" || {
		echo "$root/$binary $* failed: $actual" >&2
		return 1
	}
	[ "$actual" = "$expected" ] || {
		echo "$root/$binary $* answers \"$actual\", not \"$expected\"" >&2
		return 1
	}
}

has_configure() {
	[ -x "$1/configure" ] || {
		echo "$1 holds no configure script, so it is not FFmpeg's source" >&2
		return 1
	}
}

has_nvenc_header() {
	[ -f "$1/include/ffnvcodec/nvEncodeAPI.h" ] || {
		echo "$1 holds no include/ffnvcodec/nvEncodeAPI.h, so it is not nv-codec-headers" >&2
		return 1
	}
}

has_sdk_settings() {
	[ -f "$1/SDKSettings.json" ] || {
		echo "$1 holds no SDKSettings.json, so it is not a macOS SDK" >&2
		return 1
	}
}

! wants zig || install "zig-$ZIG_VERSION" "$ZIG_URL" "$ZIG_SHA256" "$ZIG_TREE" --strip-components=1 \
	answers "$ZIG_VERSION" zig version
! wants cargo-zigbuild || install "cargo-zigbuild-$CARGO_ZIGBUILD_VERSION" "$CARGO_ZIGBUILD_URL" "$CARGO_ZIGBUILD_SHA256" \
	"$CARGO_ZIGBUILD_TREE" --strip-components=1 \
	answers "cargo-zigbuild $CARGO_ZIGBUILD_VERSION" cargo-zigbuild --version
! wants cargo-xwin || install "cargo-xwin-$CARGO_XWIN_VERSION" "$CARGO_XWIN_URL" "$CARGO_XWIN_SHA256" \
	"$CARGO_XWIN_TREE" "" answers "cargo-xwin $CARGO_XWIN_VERSION" cargo-xwin --version
# A Rust build reads the SDK's C headers and .tbd stubs. Its Swift modules and man pages, over a
# quarter of its size, stay in the archive, since the CI hosts keep the toolchain on a tight disk.
! wants macos-sdk || install "macos-sdk-$MACOS_SDK_VERSION" "$MACOS_SDK_URL" "$MACOS_SDK_SHA256" "$MACOS_SDK_TREE" \
	"--strip-components=1 --exclude=*.swiftmodule --exclude=*/usr/share/man" has_sdk_settings
! wants ffmpeg || install "ffmpeg-$FFMPEG_VERSION" "$FFMPEG_URL" "$FFMPEG_SHA256" "$FFMPEG_TREE" \
	--strip-components=1 has_configure
! wants nv-codec-headers || install "nv-codec-headers-$NV_CODEC_HEADERS_VERSION" "$NV_CODEC_HEADERS_URL" \
	"$NV_CODEC_HEADERS_SHA256" "$NV_CODEC_HEADERS_TREE" --strip-components=1 has_nvenc_header

# Microsoft's CRT and SDK come from Microsoft's own manifest, which cargo-xwin reads and checks;
# there is no single archive to pin, so the versions and the tree digest are the pin. DONE lists
# the packages in no fixed order, so the digest leaves it out.
if wants xwin; then
	xwin="$dir/xwin-$XWIN_ID"
	if [ ! -d "$xwin" ]; then
		stage="$(mktemp -d "$dir/.xwin.XXXXXX")"
		trap 'rm -rf "$stage"' EXIT
		echo "install-toolchain: the MSVC CRT $XWIN_CRT_VERSION and Windows SDK $XWIN_SDK_VERSION"
		XWIN_CACHE_DIR="$stage" XWIN_VERSION="$XWIN_VERSION" XWIN_CRT_VERSION="$XWIN_CRT_VERSION" \
			XWIN_SDK_VERSION="$XWIN_SDK_VERSION" \
			"$dir/cargo-xwin-$CARGO_XWIN_VERSION/cargo-xwin" cache xwin ||
			fail "cargo-xwin could not fetch the MSVC CRT $XWIN_CRT_VERSION and Windows SDK $XWIN_SDK_VERSION"
		# cargo-xwin writes DONE, naming the architectures and packages, once the tree is whole.
		arches="$(head -n1 "$stage/xwin/DONE" 2>/dev/null)" || arches=""
		[[ " $arches " == *" x86_64 "* && " $arches " == *" aarch64 "* ]] ||
			fail "cargo-xwin left no x86_64 and aarch64 CRT and SDK in $stage/xwin"
		mv -T "$stage" "$xwin" 2>/dev/null || [ -d "$xwin" ] || fail "could not move $stage to $xwin"
		rm -rf "$stage"
		trap - EXIT
	fi
	verified "$xwin" "$XWIN_TREE" ./xwin/DONE
fi
