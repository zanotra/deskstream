//! How the Windows host asks FFmpeg's NVENC encoders for each video format. Kept apart from the
//! Windows code so it builds and tests on any OS.

use deskstream_proto::control::VideoFormat;

/// The FFmpeg encoder that makes `format`, and its private options. Every format starts from the
/// same BGRA texture: NVENC converts it to YUV on the GPU, in full chroma when `rgb_mode` says so,
/// and with BT.601's matrix at limited range, which FFmpeg writes into the stream's VUI for the
/// client's converter to follow.
pub fn settings(format: VideoFormat) -> (&'static str, Vec<(&'static str, &'static str)>) {
    // Lowest latency: the fastest preset tuned for it, every frame out as soon as it is encoded,
    // no B-frames to wait for, a keyframe only when the frame asks for one, and as an IDR so the
    // client can start there. The encoder caps every format at its bitrate with a buffer of one
    // frame.
    let mut options = vec![
        ("preset", "p1"),
        ("tune", "ull"),
        ("zerolatency", "1"),
        ("delay", "0"),
        ("forced-idr", "1"),
    ];
    let encoder = match format {
        VideoFormat::H264 => {
            // In constant bitrate H.264 pads every frame up to the bitrate with filler data even
            // though FFmpeg asks it not to: 72% of a desktop stream at 2560x1440. Capped variable
            // bitrate sends the same pictures without it.
            options.extend([("rc", "vbr"), ("profile", "high"), ("rgb_mode", "yuv420")]);
            "h264_nvenc"
        }
        VideoFormat::HevcMain => {
            options.extend([("rc", "cbr"), ("profile", "main"), ("rgb_mode", "yuv420")]);
            "hevc_nvenc"
        }
        VideoFormat::HevcMain444 => {
            options.extend([("rc", "cbr"), ("profile", "rext"), ("rgb_mode", "yuv444")]);
            "hevc_nvenc"
        }
        VideoFormat::HevcMain444_10 => {
            options.extend([
                ("rc", "cbr"),
                ("profile", "rext"),
                ("rgb_mode", "yuv444"),
                ("highbitdepth", "1"),
            ]);
            "hevc_nvenc"
        }
    };
    (encoder, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_chroma_formats_ask_for_yuv444_and_ten_bits_for_main_10() {
        let (encoder, options) = settings(VideoFormat::HevcMain444_10);
        assert_eq!(encoder, "hevc_nvenc");
        for option in [
            ("rgb_mode", "yuv444"),
            ("highbitdepth", "1"),
            ("profile", "rext"),
        ] {
            assert!(options.contains(&option), "{option:?}");
        }
        let (_, eight_bit) = settings(VideoFormat::HevcMain444);
        assert!(!eight_bit.iter().any(|(name, _)| *name == "highbitdepth"));
        let (encoder, h264) = settings(VideoFormat::H264);
        assert_eq!(encoder, "h264_nvenc");
        assert!(h264.contains(&("rgb_mode", "yuv420")));
    }

    #[test]
    fn h264_avoids_constant_bitrate_which_pads_it_with_filler() {
        for format in VideoFormat::ALL {
            let (_, options) = settings(format);
            let rc: Vec<_> = options.iter().filter(|(name, _)| *name == "rc").collect();
            let expected = if format == VideoFormat::H264 {
                "vbr"
            } else {
                "cbr"
            };
            assert_eq!(rc, [&("rc", expected)], "{}", format.name());
        }
    }
}
