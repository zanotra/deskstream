//! How big, how fast and at what bitrate to stream, from the display and what the client asked for.

use macstream_proto::control::VideoFormat;

/// Frame rates above this gain little on a desktop and cost encoder time.
pub const MAX_FPS: u32 = 120;

/// The capture size: the display's pixel size scaled down to fit the client's monitor, keeping the
/// aspect ratio, never scaled up. Even on both axes because 4:2:0 video needs it; a scaled size,
/// which has no pixels to keep 1:1, also a multiple of 16 on both, since the Mac's encoder took
/// 10.5 ms for a 2400x1350 frame and 8.2 ms for 2304x1296.
pub fn capture_size(display: (u32, u32), client_max: (u32, u32)) -> (u32, u32) {
    let (width, height) = (u64::from(display.0.max(2)), u64::from(display.1.max(2)));
    let (max_width, max_height) = (
        u64::from(client_max.0.max(2)),
        u64::from(client_max.1.max(2)),
    );
    // Integer arithmetic, so the limiting side lands exactly on the client's size.
    let (width, height, step) = if width <= max_width && height <= max_height {
        (width, height, 2)
    } else if width * max_height > max_width * height {
        (max_width, height * max_width / width, 16)
    } else {
        (width * max_height / height, max_height, 16)
    };
    let round = |value: u64| {
        let value = u32::try_from(value).unwrap_or(u32::MAX);
        (value - value % step).max(step)
    };
    (round(width), round(height))
}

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
    (pixels_per_second * bits_per_pixel).clamp(8e6, 400e6) as u32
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

/// Refuses a stream of `rate` pixels a second when the session's other streams take `others`
/// together. A stream alone is never refused: it streams as fast as the machine encodes, as
/// before a session had more than one. The error is a lower-case reason shown to the client after
/// a colon.
pub fn check_pixel_rate(others: u64, rate: u64) -> Result<(), String> {
    if others == 0 || others + rate <= MAX_PIXEL_RATE {
        return Ok(());
    }
    let millions = |rate: u64| rate.div_ceil(1_000_000);
    Err(format!(
        "it needs {} million pixels a second and the session's other streams take {} of the {} million it may stream",
        millions(rate),
        millions(others),
        MAX_PIXEL_RATE / 1_000_000
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_client_keeping_aspect() {
        assert_eq!(capture_size((5120, 2880), (2560, 1440)), (2560, 1440));
        assert_eq!(capture_size((3024, 1964), (1920, 1080)), (1648, 1072));
        assert_eq!(capture_size((3456, 2234), (3840, 2160)), (3328, 2160));
        assert_eq!(
            capture_size((5120, 2880), (2400, 1350)),
            (2400, 1344),
            "a scaled size is a multiple of 16"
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
        assert_eq!(frame_rate(240.0, 240), MAX_FPS);
        assert_eq!(frame_rate(120.0, 60), 60);
    }

    #[test]
    fn streams_share_the_pixel_rate() {
        let rate = pixel_rate((2560, 1440), 60);
        assert_eq!(check_pixel_rate(rate, rate), Ok(()));
        assert_eq!(check_pixel_rate(MAX_PIXEL_RATE - rate, rate), Ok(()));
        let refused = check_pixel_rate(MAX_PIXEL_RATE - rate + 1, rate).unwrap_err();
        assert!(refused.starts_with("it needs 222 million"), "{refused}");
    }

    #[test]
    fn a_stream_alone_is_never_refused() {
        let rate = pixel_rate((5120, 2880), 120);
        assert!(rate > MAX_PIXEL_RATE);
        assert_eq!(check_pixel_rate(0, rate), Ok(()));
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
