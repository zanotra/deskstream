//! What a session streams, decided the same way on every OS: the picture's size and frame rate,
//! each encoder's bitrate, and which of the client's formats the session starts in.

use macstream_net::host::StreamRequest;
use macstream_proto::control::{DisplayId, StreamInfo, VideoFormat};
use tracing::info;

use crate::sizing;

/// The picture a session's encoders make of one display, whichever format and bitrate each one
/// has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub display: DisplayId,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Overrides the bitrate [`sizing::bitrate`] would pick, in bits per second.
    pub bitrate: Option<u32>,
    /// The most the client takes, in bits per second, which neither may exceed.
    pub cap: Option<u32>,
}

impl Settings {
    /// Fits `display`, of `pixels` refreshing at `refresh_hz`, to what the client asked for.
    pub fn new(
        display: DisplayId,
        pixels: (u32, u32),
        refresh_hz: f64,
        request: &StreamRequest,
        bitrate: Option<u32>,
    ) -> Self {
        let (width, height) = sizing::capture_size(pixels, (request.max_width, request.max_height));
        let fps = sizing::frame_rate(refresh_hz, request.max_fps);
        let id = display.0;
        info!(
            display = id,
            pixels = ?pixels,
            refresh = refresh_hz,
            width,
            height,
            fps,
            cap = request.max_bitrate,
            "starting a stream"
        );
        Self {
            display,
            width,
            height,
            fps,
            bitrate,
            cap: request.max_bitrate,
        }
    }

    /// The bitrate of an encoder for `format`, divided by the session's restarts, in bits per
    /// second.
    pub fn bitrate(&self, format: VideoFormat, divisor: u32) -> u32 {
        let bitrate = self
            .bitrate
            .unwrap_or_else(|| sizing::bitrate((self.width, self.height), self.fps, format));
        let bitrate = self.cap.map_or(bitrate, |cap| bitrate.min(cap));
        bitrate / divisor.max(1)
    }

    pub fn info(&self, format: VideoFormat) -> StreamInfo {
        StreamInfo {
            format,
            width: self.width,
            height: self.height,
            fps: self.fps,
            display: self.display,
        }
    }
}

/// Opens an encoder for the first of `formats`, the client's in its order, that works, or names
/// why each failed.
pub fn first_encoder<E>(
    formats: &[VideoFormat],
    mut open: impl FnMut(VideoFormat) -> Result<E, String>,
) -> Result<(VideoFormat, E), String> {
    let mut failures = Vec::new();
    for &format in formats {
        match open(format) {
            Ok(encoder) => return Ok((format, encoder)),
            Err(error) => failures.push(error),
        }
    }
    Err(failures.join("; "))
}

#[cfg(test)]
mod tests {
    use macstream_net::host::SessionClient;
    use macstream_net::identity::Fingerprint;
    use macstream_proto::audio::ClientAudio;

    use super::*;

    fn request(max: (u32, u32), fps: u32) -> StreamRequest {
        StreamRequest {
            formats: Vec::new(),
            max_width: max.0,
            max_height: max.1,
            max_fps: fps,
            audio: ClientAudio::default(),
            show: None,
            make: Vec::new(),
            client: SessionClient {
                name: "PC".into(),
                fingerprint: Fingerprint([7; 32]),
            },
            max_bitrate: None,
        }
    }

    #[test]
    fn settings_fit_the_display_to_the_client() {
        let settings = Settings::new(
            DisplayId(3),
            (5120, 2880),
            120.0,
            &request((2560, 1440), 60),
            None,
        );
        assert_eq!(
            settings,
            Settings {
                display: DisplayId(3),
                width: 2560,
                height: 1440,
                fps: 60,
                bitrate: None,
                cap: None,
            }
        );
        let full = sizing::bitrate((2560, 1440), 60, VideoFormat::HevcMain444_10);
        assert_eq!(settings.bitrate(VideoFormat::HevcMain444_10, 1), full);
        assert_eq!(settings.bitrate(VideoFormat::HevcMain444_10, 2), full / 2);
        assert_eq!(settings.bitrate(VideoFormat::HevcMain444_10, 0), full);
    }

    #[test]
    fn an_override_replaces_the_chosen_bitrate_but_still_divides() {
        let settings = Settings::new(
            DisplayId(1),
            (1920, 1080),
            60.0,
            &request((1920, 1080), 60),
            Some(50_000_000),
        );
        assert_eq!(settings.bitrate(VideoFormat::H264, 1), 50_000_000);
        assert_eq!(settings.bitrate(VideoFormat::HevcMain, 4), 12_500_000);
    }

    #[test]
    fn the_clients_cap_bounds_the_chosen_bitrate_and_an_override() {
        let capped = StreamRequest {
            max_bitrate: Some(20_000_000),
            ..request((2560, 1440), 60)
        };
        let settings = Settings::new(DisplayId(1), (2560, 1440), 60.0, &capped, None);
        // 33 Mb/s chosen for 4:4:4 at this size; HEVC 4:2:0's 22 Mb/s is near the cap.
        assert_eq!(settings.bitrate(VideoFormat::HevcMain444_10, 1), 20_000_000);
        assert_eq!(settings.bitrate(VideoFormat::HevcMain444_10, 2), 10_000_000);
        let settings = Settings::new(DisplayId(1), (640, 360), 30.0, &capped, None);
        assert_eq!(
            settings.bitrate(VideoFormat::HevcMain, 1),
            8_000_000,
            "a cap above the choice changes nothing"
        );
        let settings = Settings::new(DisplayId(1), (2560, 1440), 60.0, &capped, Some(50_000_000));
        assert_eq!(settings.bitrate(VideoFormat::H264, 1), 20_000_000);
    }

    #[test]
    fn the_first_format_that_opens_wins() {
        let formats = [
            VideoFormat::HevcMain444_10,
            VideoFormat::HevcMain,
            VideoFormat::H264,
        ];
        let mut tried = Vec::new();
        let opened = first_encoder(&formats, |format| {
            tried.push(format);
            if format == VideoFormat::HevcMain444_10 {
                Err("no 4:4:4".to_owned())
            } else {
                Ok(format.name())
            }
        });
        assert_eq!(
            opened,
            Ok((VideoFormat::HevcMain, VideoFormat::HevcMain.name()))
        );
        assert_eq!(tried, [VideoFormat::HevcMain444_10, VideoFormat::HevcMain]);
    }

    #[test]
    fn with_no_format_opening_every_failure_is_named() {
        let opened = first_encoder(&[VideoFormat::HevcMain, VideoFormat::H264], |format| {
            Err::<(), _>(format!("{} failed", format.name()))
        });
        assert_eq!(
            opened,
            Err(format!(
                "{} failed; {} failed",
                VideoFormat::HevcMain.name(),
                VideoFormat::H264.name()
            ))
        );
    }
}
