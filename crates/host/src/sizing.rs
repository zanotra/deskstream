//! How big, how fast and at what bitrate to stream, from the display and what the client asked for.

use macstream_proto::control::VideoFormat;

/// Frame rates above this gain little on a desktop and cost encoder time.
pub const MAX_FPS: u32 = 120;

/// The capture size: the display's pixel size scaled down to fit the client's monitor, keeping the
/// aspect ratio, never scaled up, and even on both axes because 4:2:0 video needs it.
pub fn capture_size(display: (u32, u32), client_max: (u32, u32)) -> (u32, u32) {
    let (width, height) = (u64::from(display.0.max(2)), u64::from(display.1.max(2)));
    let (max_width, max_height) = (
        u64::from(client_max.0.max(2)),
        u64::from(client_max.1.max(2)),
    );
    // Integer arithmetic, so the limiting side lands exactly on the client's size.
    let (width, height) = if width <= max_width && height <= max_height {
        (width, height)
    } else if width * max_height > max_width * height {
        (max_width, height * max_width / width)
    } else {
        (width * max_height / height, max_height)
    };
    let even = |value: u64| (u32::try_from(value).unwrap_or(u32::MAX) & !1).max(2);
    (even(width), even(height))
}

/// The frame rate: the slower of the display and the client's monitor, capped at [`MAX_FPS`].
/// Displays that report no refresh rate (some external and virtual ones) count as 60 Hz.
pub fn frame_rate(display_hz: f64, client_max: u32) -> u32 {
    let display = if display_hz >= 1.0 {
        display_hz.round() as u32
    } else {
        60
    };
    display.min(client_max.max(1)).min(MAX_FPS)
}

/// Average bitrate in bits per second, clamped to 8..=200 Mbps: 0.1 bits per pixel per frame for
/// HEVC 4:2:0, 40% more for H.264, and half as much again for 4:4:4, which carries twice the
/// colour samples. Desktop content is sharp text and flat colour that must stay crisp at low
/// latency, which needs more than film-like content: 2560x1440 at 60 fps gets 22 Mbps in 4:2:0
/// and 33 Mbps in 4:4:4, the Mac's native 5K at 60 fps 133 Mbps in 4:4:4. The ceiling keeps a
/// frame's time on a gigabit LAN near 3 ms at 60 fps.
pub fn bitrate(size: (u32, u32), fps: u32, format: VideoFormat) -> u32 {
    let pixels_per_second = f64::from(size.0) * f64::from(size.1) * f64::from(fps);
    let bits_per_pixel = match format {
        VideoFormat::H264 => 0.14,
        VideoFormat::HevcMain => 0.1,
        VideoFormat::HevcMain444 | VideoFormat::HevcMain444_10 => 0.15,
    };
    (pixels_per_second * bits_per_pixel).clamp(8e6, 200e6) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_client_keeping_aspect() {
        assert_eq!(capture_size((5120, 2880), (2560, 1440)), (2560, 1440));
        assert_eq!(capture_size((3024, 1964), (1920, 1080)), (1662, 1080));
        assert_eq!(capture_size((3456, 2234), (3840, 2160)), (3340, 2160));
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
    fn bitrate_follows_pixels_and_format() {
        use VideoFormat::*;
        assert_eq!(bitrate((2560, 1440), 60, HevcMain), 22_118_400);
        assert!(bitrate((2560, 1440), 60, H264) > bitrate((2560, 1440), 60, HevcMain));
        assert_eq!(bitrate((2560, 1440), 60, HevcMain444_10), 33_177_600);
        assert_eq!(bitrate((5120, 2880), 60, HevcMain444_10), 132_710_400);
        assert_eq!(bitrate((640, 360), 30, HevcMain), 8_000_000);
        assert_eq!(bitrate((7680, 4320), 120, HevcMain444_10), 200_000_000);
    }
}
