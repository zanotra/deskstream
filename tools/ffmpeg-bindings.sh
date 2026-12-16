#!/usr/bin/env bash
# Regenerates the FFmpeg bindings (crates/ffmpeg/src/sys/) from the headers of the FFmpeg that
# build-ffmpeg.sh builds, for the MSVC target the Windows apps ship for. Run it after
# `tools/cross.sh windows build`, whenever FFmpeg's version or the functions the client or the
# host call change. Needs bindgen-cli on PATH (`cargo install bindgen-cli`) and libclang.
#
# The apps load the DLLs at run time, so the functions come as one table per DLL, each
# refusing to load unless every function is there.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
ffmpeg="$repo/target/x86_64-pc-windows-msvc/ffmpeg"
xwin="$repo/target/xwin/xwin"
out="$repo/crates/ffmpeg/src/sys"
[ -d "$ffmpeg/include" ] && [ -d "$xwin" ] ||
	{ echo "ffmpeg-bindings: run tools/cross.sh windows build first" >&2; exit 1; }
mkdir -p "$out"

clang_args=(--target=x86_64-pc-windows-msvc -I"$ffmpeg/include"
	-isystem"$xwin/crt/include" -isystem"$xwin/sdk/include/ucrt" -isystem"$xwin/sdk/include/um"
	-isystem"$xwin/sdk/include/shared")
common=(--no-layout-tests --no-doc-comments --use-core --merge-extern-blocks
	--rust-target 1.85 --rust-edition 2024)

# Structures the apps never look inside. Allowlisted too, since bindgen leaves out an opaque type
# that fields name only through its typedef.
opaque='AVCodec|AVCodecInternal|AVDictionary|AVClass|AVOption|AVChannelLayout|AVFrameSideData'
opaque+='|AVPacketSideData|AVHWAccel|AVCodecDescriptor|RcOverride|AVBuffer'

bindgen "$here/ffmpeg/bindings.h" "${common[@]}" -o "$out/types.rs" \
	--allowlist-type 'AVCodecContext|AVFrame|AVPacket|AVBufferRef|AVHWDeviceContext|AVD3D11VADeviceContext' \
	--allowlist-type 'AVHWFramesContext|AVD3D11VAFramesContext|AVPictureType' \
	--allowlist-type 'AVPixelFormat|AVCodecID|AVHWDeviceType|AVColorRange|AVColorSpace' \
	--allowlist-var 'AV_CODEC_FLAG_LOW_DELAY|AV_PKT_FLAG_KEY|AV_LOG_.*|AV_ERROR_MAX_STRING_SIZE' \
	--allowlist-var 'AV_OPT_SEARCH_CHILDREN' \
	--allowlist-var 'LIBAVCODEC_VERSION_MAJOR|LIBAVUTIL_VERSION_MAJOR' \
	--blocklist-type 'ID3D11.*' --blocklist-file '.*/sdk/include/.*' \
	--opaque-type "$opaque" --allowlist-type "$opaque" \
	--newtype-enum 'AVPixelFormat|AVCodecID|AVHWDeviceType|AVColorRange|AVColorSpace|AVPictureType' \
	--raw-line '#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]' \
	--raw-line '#![allow(clippy::all)]' \
	--raw-line '// From the Windows SDK, whose headers are left out.' \
	--raw-line 'pub type UINT = core::ffi::c_uint;' \
	--raw-line 'pub type va_list = *mut core::ffi::c_char;' \
	--raw-line 'pub const EAGAIN: core::ffi::c_int = 11;' \
	--raw-line 'pub type ID3D11Device = core::ffi::c_void;' \
	--raw-line 'pub type ID3D11DeviceContext = core::ffi::c_void;' \
	--raw-line 'pub type ID3D11VideoDevice = core::ffi::c_void;' \
	--raw-line 'pub type ID3D11VideoContext = core::ffi::c_void;' \
	--raw-line 'pub type ID3D11Texture2D = core::ffi::c_void;' \
	-- "${clang_args[@]}"

# table <file> <struct name> <functions>
table() {
	bindgen "$here/ffmpeg/bindings.h" "${common[@]}" -o "$out/$1" \
		--allowlist-function "$3" --blocklist-type '.*' \
		--dynamic-loading "$2" --dynamic-link-require-all \
		--raw-line '#![allow(non_camel_case_types, non_snake_case, dead_code)]' \
		--raw-line '#![allow(clippy::all)]' \
		--raw-line 'use super::types::*;' \
		-- "${clang_args[@]}"
}
table avcodec.rs Avcodec 'avcodec_version|avcodec_find_decoder|avcodec_find_encoder_by_name|avcodec_alloc_context3|avcodec_free_context|avcodec_open2|avcodec_send_packet|avcodec_receive_frame|avcodec_send_frame|avcodec_receive_packet|avcodec_flush_buffers|av_packet_alloc|av_packet_free|av_packet_unref'
table avutil.rs Avutil 'avutil_version|av_hwdevice_ctx_alloc|av_hwdevice_ctx_init|av_hwframe_ctx_alloc|av_hwframe_ctx_init|av_hwframe_get_buffer|av_buffer_ref|av_buffer_unref|av_frame_alloc|av_frame_free|av_opt_set|av_log_set_level|av_log_set_callback|av_log_format_line2|av_strerror|av_get_pix_fmt_name'
