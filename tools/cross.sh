#!/usr/bin/env bash
# Runs a cargo command for the macOS host or the Windows client on a Linux x64 machine, with the
# pinned cross toolchain (toolchain.env). CI lints and builds both apps this way on the Linux
# runners, and so can a developer.
#
# Usage: cross.sh <macos|windows> <cargo command> [arguments…]
#   cross.sh macos clippy -p deskstream-host --all-targets -- -D warnings
#   cross.sh windows build --release -p deskstream-client
#
# The target is added for you: aarch64-apple-darwin or x86_64-pc-windows-msvc.
#
# Environment:
#   DESKSTREAM_TOOLCHAIN_DIR  where the toolchain lives. Defaults to the runner's tool cache in CI
#                            and ~/.cache/logicly-toolchain elsewhere; see toolchain.env on sharing.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
# shellcheck source-path=SCRIPTDIR source=toolchain.env
. "$here/toolchain.env"

fail() {
	echo "cross: $*" >&2
	exit 1
}

[ $# -ge 2 ] || {
	echo "usage: $(basename "$0") <macos|windows> <cargo command> [arguments…]" >&2
	exit 2
}
platform="$1"
command="$2"
shift 2

if [ -n "${DESKSTREAM_TOOLCHAIN_DIR:-}" ]; then
	toolchain="$DESKSTREAM_TOOLCHAIN_DIR"
elif [ -n "${RUNNER_TOOL_CACHE:-}" ]; then
	toolchain="$RUNNER_TOOL_CACHE/logicly-toolchain"
else
	toolchain="$HOME/.cache/logicly-toolchain"
fi

case "$platform" in
macos)
	bash "$here/install-toolchain.sh" "$toolchain" zig cargo-zigbuild macos-sdk
	toolchain="$(cd "$toolchain" && pwd)"
	export PATH="$toolchain/zig-$ZIG_VERSION:$toolchain/cargo-zigbuild-$CARGO_ZIGBUILD_VERSION:$PATH"
	target=aarch64-apple-darwin
	rustup target add "$target" >/dev/null
	export SDKROOT="$toolchain/macos-sdk-$MACOS_SDK_VERSION"
	# Zig compiles the C (aws-lc among it), but its Mach-O linker crashes on aws-lc, so rustc's
	# bundled lld links instead. With --target given, RUSTFLAGS reaches only the target's code.
	export RUSTFLAGS="-C linker=rust-lld -C linker-flavor=ld64.lld -C link-arg=-headerpad_max_install_names"
	# cargo-zigbuild names its build command zigbuild; its other commands keep cargo's names.
	[ "$command" != build ] || command=zigbuild
	cd "$repo"
	exec cargo-zigbuild "$command" --target "$target" "$@"
	;;
windows)
	bash "$here/install-toolchain.sh" "$toolchain" zig cargo-xwin xwin ffmpeg nv-codec-headers
	toolchain="$(cd "$toolchain" && pwd)"
	export PATH="$toolchain/cargo-xwin-$CARGO_XWIN_VERSION:$PATH"
	export XWIN_VERSION XWIN_CRT_VERSION XWIN_SDK_VERSION
	target=x86_64-pc-windows-msvc
	rustup target add "$target" >/dev/null
	# cargo-xwin writes clang-cl, lld-link and llvm-lib links into its cache directory, aimed at this
	# build's clang and rustup. In the shared toolchain directory they would outlive the job whose
	# rustup they point into and change a tree install-toolchain.sh holds to its digest, so each
	# checkout gets a cache directory of its own where only the CRT and the SDK link into the
	# shared tree.
	export XWIN_CACHE_DIR="$repo/target/xwin"
	rm -rf "$XWIN_CACHE_DIR"
	mkdir -p "$XWIN_CACHE_DIR/xwin" "$XWIN_CACHE_DIR/bin"
	shared_xwin="$toolchain/xwin-$XWIN_ID/xwin"
	ln -s "$shared_xwin/crt" "$XWIN_CACHE_DIR/xwin/crt"
	ln -s "$shared_xwin/sdk" "$XWIN_CACHE_DIR/xwin/sdk"
	cp "$shared_xwin/DONE" "$XWIN_CACHE_DIR/xwin/DONE"
	# C compiles with Zig's clang rather than the host's, which may be older than the CRT accepts.
	# cargo-xwin passes the CRT's and the SDK's includes as clang-cl's `/imsvc <dir>`, which plain
	# clang reads as a file name, so the wrapper turns each into the include it means.
	zig_dir="$toolchain/zig-$ZIG_VERSION"
	cat >"$XWIN_CACHE_DIR/bin/clang" <<-WRAPPER
	#!/bin/sh
	case "\$0" in
	*clang-cl) exec "$zig_dir/zig" clang --driver-mode=cl -resource-dir "$zig_dir/lib" "\$@" ;;
	esac
	include=
	for arg do
		shift
		if [ -n "\$include" ]; then
			set -- "\$@" -Xclang -internal-isystem -Xclang "\$arg"
			include=
		elif [ "\$arg" = /imsvc ]; then
			include=1
		else
			set -- "\$@" "\$arg"
		fi
	done
	exec "$zig_dir/zig" clang -resource-dir "$zig_dir/lib" "\$@"
	WRAPPER
	chmod +x "$XWIN_CACHE_DIR/bin/clang"
	ln -s clang "$XWIN_CACHE_DIR/bin/clang-cl"
	# winresource takes the path of a single executable. Use the pinned Zig resource compiler.
	export RC_PATH="$XWIN_CACHE_DIR/bin/rc"
	cat >"$RC_PATH" <<-WRAPPER
	#!/bin/sh
	exec "$zig_dir/zig" rc "\$@"
	WRAPPER
	chmod +x "$RC_PATH"
	export PATH="$XWIN_CACHE_DIR/bin:$PATH"
	# The llvm-ar cargo-xwin runs as llvm-lib.
	rustup component add llvm-tools >/dev/null
	# The CRT is linked into the binary rather than taken from the Visual C++ redistributable,
	# which a clean Windows does not have.
	export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
	cd "$repo"
	env_file="$XWIN_CACHE_DIR/$target.env"
	cargo xwin env --target "$target" >"$env_file" || fail "cargo xwin env --target $target failed"
	# cargo-xwin's empty RUSTFLAGS would override the per-target flags above.
	sed -i -e '/^export RUSTFLAGS="";$/d' "$env_file"
	# shellcheck source=/dev/null
	. "$env_file"
	# The client and the host load FFmpeg's DLLs from their own folder, so they go where cargo
	# puts them, with the licenses that have to travel with them.
	ffmpeg="$repo/target/$target/ffmpeg"
	PATH="$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin:$PATH" \
		bash "$here/build-ffmpeg.sh" "$toolchain/ffmpeg-$FFMPEG_VERSION" \
		"$toolchain/nv-codec-headers-$NV_CODEC_HEADERS_VERSION" "$ffmpeg"
	for profile in debug release; do
		mkdir -p "$repo/target/$target/$profile"
		cp "$ffmpeg"/bin/*.dll "$repo/target/$target/$profile/"
		cp "$ffmpeg/COPYING.LGPLv2.1" "$repo/target/$target/$profile/FFmpeg-COPYING.LGPLv2.1.txt"
		cp "$ffmpeg/nv-codec-headers-LICENSE" "$repo/target/$target/$profile/nv-codec-headers-LICENSE.txt"
	done
	exec cargo "$command" --target "$target" "$@"
	;;
*)
	fail "no platform $platform; use macos or windows"
	;;
esac
