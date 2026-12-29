//! How big, how fast and at what bitrate to stream, from the display and what the client asked for.

use deskstream_proto::control::VideoFormat;

/// The capture size: the display's pixel size scaled down to fit the client's monitor, keeping the
/// aspect ratio, never scaled up. Even on both axes because 4:2:0 video needs it. A scaled side
/// that meets the client's stays as asked, so the picture fills the monitor without a second
/// scale; the other is a multiple of 16, since the Mac's encoder took 10.5 ms for a 2400x1350
/// frame and 8.2 ms for 2304x1296.
pub fn capture_size(display: (u32, u32), client_max: (u32, u32)) -> (u32, u32) {
    let (width, height) = (u64::from(display.0.max(2)), u64::from(display.1.max(2)));
    let (max_width, max_height) = (
        u64::from(client_max.0.max(2)),
        u64::from(client_max.1.max(2)),
    );
    let round = |value: u64, step: u32| {
        let value = u32::try_from(value).unwrap_or(u32::MAX);
        (value - value % step).max(step)
    };
    if width <= max_width && height <= max_height {
        return (round(width, 2), round(height, 2));
    }
    // Integer arithmetic, so the limiting side lands exactly on the client's size.
    let (width, height) = if width * max_height > max_width * height {
        (max_width, height * max_width / width)
    } else {
        (width * max_height / height, max_height)
    };
    let side = |side: u64, max: u64| round(side, if side == max { 2 } else { 16 });
    (side(width, max_width), side(height, max_height))
}

/// The highest frame rate the host targets for one stream. A Mac's encoder takes 8 to 9 ms for
/// 2560x1440, which leaves nothing above 120; NVENC on an RTX 4090 takes under 4 ms.
const MAX_FPS: u32 = if cfg!(target_os = "macos") {
    120
} else {
    deskstream_proto::control::MAX_FPS
};

/// The frame rate: the slower of the display and the client's monitor, capped at [`MAX_FPS`].
/// Displays that report no refresh rate (some external and virtual ones) count as 60 Hz.
pub fn frame_rate(display_hz: f64, client_max: u32) -> u32 {
    display_rate(display_hz).min(client_max.max(1)).min(MAX_FPS)
}

fn display_rate(display_hz: f64) -> u32 {
    if display_hz >= 1.0 {
        display_hz.round() as u32
    } else {
        60
    }
}

/// The shortest time between captured frames, as a fraction of a second `(value, timescale)`, for
/// a stream of `fps` from a display refreshing at `display_hz`. A minimum of exactly one frame
/// makes ScreenCaptureKit drop the frames that arrive a hair early: a 60 fps stream of a 60 Hz
/// display got 57.3 frames a second, and none lost with no minimum. So a stream at the display's
/// rate has none. A slower one keeps exactly its frame: less lets frames come faster than the
/// stream's rate, which at 4K is faster than the encoder, and they wait in the capture queue.
pub fn capture_interval(fps: u32, display_hz: f64) -> (i64, i32) {
    if fps >= display_rate(display_hz) {
        (0, 1)
    } else {
        (1, i32::try_from(fps.max(1)).unwrap_or(i32::MAX))
    }
}

/// Average bitrate in bits per second, clamped to 8..=400 Mbps: 0.27 bits per pixel per frame for
/// HEVC 4:2:0, 40% more for H.264, and half as much again for 4:4:4, which carries twice the
/// colour samples. The Mac's low-latency encoder drops frames rather than miss its rate, so busy
/// desktop content needs this much to arrive whole: at 75 Mbps it lost two frames of three of a
/// busy 3840x2160 at 60 fps in 4:4:4, which now gets 199 Mbps and keeps them all. 2560x1440 at
/// 120 fps in 4:2:0 gets 119 Mbps; the ceiling covers the Mac's native 5K at 60 fps in 4:4:4.
pub fn bitrate(size: (u32, u32), fps: u32, format: VideoFormat) -> u32 {
    let pixels_per_second = f64::from(size.0) * f64::from(size.1) * f64::from(fps);
    let bits_per_pixel = match format {
        VideoFormat::H264 => 0.37,
        VideoFormat::HevcMain => 0.27,
        VideoFormat::HevcMain444 | VideoFormat::HevcMain444_10 => 0.4,
    };
    // A busy 4K120 x264 stream outran the LAN at 368 Mbps. Leave headroom
    // below the highest rate that delivered every frame (240 Mbps).
    let ceiling = if cfg!(target_os = "macos") && mac_uses_x264(size, fps, format) {
        200e6
    } else {
        400e6
    };
    (pixels_per_second * bits_per_pixel).clamp(8e6, ceiling) as u32
}

/// The most pixels a second one session's streams capture and encode together, so that each
/// still encodes at its frame rate. Measured on an M5 Pro MacBook Pro in HEVC 4:4:4 10-bit, with
/// 4:2:0 the same: one 3840x2160 stream at 60 fps (498 million) took 7.5 to 9 ms a frame at the
/// median and 16 ms at p95, and two 2560x1440 streams at 60 fps (442 million) 5 to 6 ms and 15
/// ms. Three 2560x1440 streams (663 million) managed only 50 fps each, and two 3840x2160 streams
/// 35 fps each. The ceiling lies between, near 560 million; 498 to 663 million is unmeasured.
pub const MAX_PIXEL_RATE: u64 = 3840 * 2160 * 60;

/// The pixels a second a stream of `size` at `fps` captures and encodes.
pub fn pixel_rate(size: (u32, u32), fps: u32) -> u64 {
    u64::from(size.0) * u64::from(size.1) * u64::from(fps)
}

/// Keep ordinary H.264 and all HEVC streams on VideoToolbox. A single
/// high-refresh stream may exceed the pixel budget shared by hardware streams.
pub(crate) fn mac_uses_x264(size: (u32, u32), fps: u32, format: VideoFormat) -> bool {
    format == VideoFormat::H264 && fps > 60 && pixel_rate(size, fps) > MAX_PIXEL_RATE
}

/// The lowest frame rate streams share [`MAX_PIXEL_RATE`] down to. A stream that would take
/// them below it is refused instead.
pub const MIN_SHARED_FPS: u32 = 30;

/// A stream's picture size and the frame rate it would have alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub size: (u32, u32),
    pub fps: u32,
}

/// The frame rate a session's `streams`, by slot, stay at or under so that together they capture
/// at most [`MAX_PIXEL_RATE`], the same for each, or None for a stream alone, which streams as
/// fast as the machine encodes.
pub fn shared_fps(streams: &[Option<Want>]) -> Option<u32> {
    let streams: Vec<&Want> = streams.iter().flatten().collect();
    if streams.len() < 2 {
        return None;
    }
    let pixels: u64 = streams
        .iter()
        .map(|stream| pixel_rate(stream.size, 1))
        .sum();
    Some(u32::try_from(MAX_PIXEL_RATE / pixels.max(1)).unwrap_or(u32::MAX))
}

/// The frame rate `want` streams at under `share`, from [`shared_fps`].
pub fn fitted_fps(want: u32, share: Option<u32>) -> u32 {
    share.map_or(want, |share| want.min(share))
}

/// [`shared_fps`] for `streams`, refused when it would slow one of them below both
/// [`MIN_SHARED_FPS`] and the rate it wants. The error is a lower-case reason shown to the
/// client after a colon.
pub fn check_share(streams: &[Option<Want>]) -> Result<Option<u32>, String> {
    let share = shared_fps(streams);
    let mut streams = streams.iter().flatten();
    let starved = streams
        .clone()
        .any(|stream| fitted_fps(stream.fps, share) < stream.fps.min(MIN_SHARED_FPS));
    if starved {
        return Err(format!(
            "{} streams would share the {} million pixels a second it may stream at {} fps each, under the {MIN_SHARED_FPS} it shares down to",
            streams.by_ref().count(),
            MAX_PIXEL_RATE / 1_000_000,
            share.unwrap_or_default()
        ));
    }
    Ok(share)
}

/// The slots of the streams whose frame rate going from `before` to `after` changes, apart from
/// any whose own want changed, which starts at its new rate.
pub fn refitted(before: &[Option<Want>], after: &[Option<Want>]) -> Vec<usize> {
    let (was, now) = (shared_fps(before), shared_fps(after));
    before
        .iter()
        .zip(after)
        .enumerate()
        .filter_map(|(slot, pair)| match pair {
            (Some(old), Some(new)) if old == new => Some((slot, new.fps)),
            _ => None,
        })
        .filter(|&(_, fps)| fitted_fps(fps, was) != fitted_fps(fps, now))
        .map(|(slot, _)| slot)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_client_keeping_aspect() {
        assert_eq!(capture_size((5120, 2880), (2560, 1440)), (2560, 1440));
        assert_eq!(capture_size((3840, 2160), (1920, 1080)), (1920, 1080));
        assert_eq!(capture_size((3024, 1964), (1920, 1080)), (1648, 1080));
        assert_eq!(capture_size((3456, 2234), (3840, 2160)), (3328, 2160));
        assert_eq!(
            capture_size((5120, 2880), (2400, 1500)),
            (2400, 1344),
            "the side that does not meet the client's is a multiple of 16"
        );
        assert_eq!(
            capture_size((2732, 1536), (1366, 768)),
            (1366, 768),
            "both sides meet the client's"
        );
        assert_eq!(capture_size((2560, 1440), (2304, 1296)), (2304, 1296));
    }

    #[test]
    fn never_scales_up_and_stays_even() {
        assert_eq!(capture_size((1920, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(capture_size((1921, 1081), (3840, 2160)), (1920, 1080));
        assert_eq!(capture_size((0, 0), (0, 0)), (2, 2));
    }

    #[test]
    fn frame_rate_takes_the_slower_side() {
        assert_eq!(frame_rate(120.0, 144), 120);
        assert_eq!(frame_rate(59.94, 144), 60);
        assert_eq!(frame_rate(0.0, 144), 60);
        let most = if cfg!(target_os = "macos") { 120 } else { 240 };
        assert_eq!(frame_rate(540.0, 540), most);
        assert_eq!(frame_rate(120.0, 60), 60);
    }

    fn want(size: (u32, u32), fps: u32) -> Option<Want> {
        Some(Want { size, fps })
    }

    #[test]
    fn streams_share_one_frame_rate_under_the_pixel_rate() {
        let uhd = want((3840, 2160), 60);
        let qhd = want((2560, 1440), 60);
        assert_eq!(check_share(&[uhd, uhd]), Ok(Some(30)));
        assert_eq!(check_share(&[qhd, qhd, qhd]), Ok(Some(45)));
        assert_eq!(check_share(&[uhd, qhd]), Ok(Some(41)));
        assert_eq!(fitted_fps(60, Some(41)), 41);
        assert_eq!(
            fitted_fps(24, Some(41)),
            24,
            "one wanting less keeps its own"
        );
        assert_eq!(check_share(&[qhd, qhd]), Ok(Some(67)));
        assert_eq!(
            fitted_fps(60, Some(67)),
            60,
            "two that fit stream as they want"
        );
    }

    #[test]
    fn a_share_below_the_floor_is_refused() {
        let uhd = want((3840, 2160), 60);
        let refused = check_share(&[uhd, uhd, want((640, 480), 60)]).unwrap_err();
        assert!(refused.starts_with("3 streams would share"), "{refused}");
        assert!(refused.contains("at 29 fps each"), "{refused}");
        // Streams wanting no more than the share are not slowed, so none starves.
        let slow = want((3840, 2160), 24);
        assert_eq!(
            check_share(&[slow, slow, want((640, 480), 24)]),
            Ok(Some(29))
        );
    }

    #[test]
    fn a_stream_alone_is_never_slowed_or_refused() {
        let huge = want((7680, 4320), 120);
        assert!(pixel_rate((7680, 4320), 120) > MAX_PIXEL_RATE);
        assert_eq!(check_share(&[huge, None]), Ok(None));
        assert_eq!(fitted_fps(120, None), 120);
        assert_eq!(check_share(&[]), Ok(None));
    }

    #[test]
    fn streams_whose_share_changes_restart() {
        let uhd = want((3840, 2160), 60);
        let qhd = want((2560, 1440), 60);
        let slow = want((2560, 1440), 24);
        assert_eq!(
            refitted(&[uhd, None, slow], &[uhd, qhd, slow]),
            [0],
            "one opening slows the others, apart from one already slower"
        );
        assert_eq!(refitted(&[uhd, qhd, slow], &[uhd, None, slow]), [0]);
        assert_eq!(
            refitted(&[uhd, qhd], &[uhd, uhd]),
            [0],
            "a switch to a larger display slows the other, not itself"
        );
        assert_eq!(
            refitted(&[qhd, None], &[qhd, qhd]),
            [] as [usize; 0],
            "a pair that fits slows none"
        );
    }

    #[test]
    fn capture_waits_only_below_the_display_rate() {
        assert_eq!(capture_interval(60, 60.0), (0, 1));
        assert_eq!(capture_interval(120, 119.88), (0, 1));
        assert_eq!(
            capture_interval(60, 0.0),
            (0, 1),
            "an unknown rate counts as 60 Hz"
        );
        assert_eq!(capture_interval(60, 120.0), (1, 60));
        assert_eq!(
            capture_interval(120, 144.0),
            (1, 120),
            "above the stream's top rate"
        );
    }

    #[test]
    fn mac_software_encoding_is_limited_to_high_rate_h264() {
        use VideoFormat::*;
        let uhd = (3840, 2160);
        assert!(mac_uses_x264(uhd, 120, H264));
        assert!(!mac_uses_x264(uhd, 60, H264));
        assert!(!mac_uses_x264((5120, 2880), 60, H264));
        assert!(!mac_uses_x264((2560, 1440), 120, H264));
        assert!(!mac_uses_x264(uhd, 120, HevcMain));
        assert!(!mac_uses_x264(uhd, 120, HevcMain444_10));
        assert_eq!(
            bitrate(uhd, 120, H264),
            if cfg!(target_os = "macos") {
                200_000_000
            } else {
                368_271_360
            }
        );
    }

    #[test]
    fn bitrate_follows_pixels_and_format() {
        use VideoFormat::*;
        assert_eq!(bitrate((3840, 2160), 60, HevcMain444_10), 199_065_600);
        assert_eq!(bitrate((2560, 1440), 120, HevcMain), 119_439_360);
        assert!(bitrate((2560, 1440), 60, H264) > bitrate((2560, 1440), 60, HevcMain));
        assert_eq!(bitrate((5120, 2880), 60, HevcMain444_10), 353_894_400);
        assert_eq!(bitrate((640, 360), 30, HevcMain), 8_000_000);
        assert_eq!(bitrate((7680, 4320), 120, HevcMain444_10), 400_000_000);
    }
}
