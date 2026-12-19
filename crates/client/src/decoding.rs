//! What this computer's GPU decodes, kept between sessions: making the GPU device takes about
//! 80 ms on a PC, longer than the handshake, and the session's hello must say what the GPU
//! decodes.

use anyhow::Result;
use deskstream_proto::control::VideoFormat;
use serde::{Deserialize, Serialize};

/// The formats the GPU decodes and shows, as measured on one adapter, driver and screen size.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decoding {
    /// The adapter and driver measured; empty when they could not be read, which never matches.
    pub gpu: String,
    pub screen: (u32, u32),
    /// Each format, best first, with the most bytes one frame of `screen` may take for the
    /// decoder, None when the GPU would not say.
    pub formats: Vec<(VideoFormat, Option<u32>)>,
}

impl Decoding {
    /// Whether this was measured on `gpu` for `screen`, so it still holds.
    pub fn fits(&self, gpu: &str, screen: (u32, u32)) -> bool {
        !gpu.is_empty() && self.gpu == gpu && self.screen == screen
    }

    pub fn decodes(&self, format: VideoFormat) -> bool {
        self.formats
            .iter()
            .any(|&(decodable, _)| decodable == format)
    }

    /// The formats to ask the host for, every one or only `wanted`, and the frame limit for
    /// them: the smallest any of them has.
    pub fn offer(&self, wanted: Option<VideoFormat>) -> Result<(Vec<VideoFormat>, Option<u32>)> {
        let offered: Vec<_> = self
            .formats
            .iter()
            .filter(|&&(format, _)| wanted.is_none_or(|wanted| wanted == format))
            .collect();
        if offered.is_empty() {
            let decodable: Vec<_> = self.formats.iter().map(|&(format, _)| format).collect();
            match wanted {
                Some(format) => anyhow::bail!(
                    "{} cannot decode {} in hardware; it decodes {}",
                    crate::this_computer(),
                    format.name(),
                    VideoFormat::names(&decodable)
                ),
                None => anyhow::bail!(
                    "{}'s GPU decodes neither HEVC nor H.264 in hardware",
                    crate::this_computer()
                ),
            }
        }
        let limit = offered.iter().filter_map(|&&(_, limit)| limit).min();
        Ok((offered.iter().map(|&&(format, _)| format).collect(), limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoFormat::*;

    fn measured() -> Decoding {
        Decoding {
            gpu: "10de:2684 driver 1".into(),
            screen: (2560, 1440),
            formats: vec![
                (HevcMain444_10, Some(5_000)),
                (HevcMain, Some(6_000)),
                (H264, None),
            ],
        }
    }

    #[test]
    fn offers_every_format_or_the_one_wanted_with_the_smallest_limit() {
        let decoding = measured();
        assert_eq!(
            decoding.offer(None).unwrap(),
            (vec![HevcMain444_10, HevcMain, H264], Some(5_000))
        );
        assert_eq!(
            decoding.offer(Some(HevcMain)).unwrap(),
            (vec![HevcMain], Some(6_000))
        );
        assert_eq!(decoding.offer(Some(H264)).unwrap(), (vec![H264], None));
        let error = decoding.offer(Some(HevcMain444)).unwrap_err().to_string();
        assert!(error.contains("cannot decode HEVC 4:4:4"), "{error}");
        assert!(Decoding::default().offer(None).is_err());
    }

    #[test]
    fn holds_only_for_the_same_gpu_driver_and_screen() {
        let decoding = measured();
        assert!(decoding.fits("10de:2684 driver 1", (2560, 1440)));
        assert!(!decoding.fits("10de:2684 driver 2", (2560, 1440)));
        assert!(!decoding.fits("10de:2684 driver 1", (3840, 2160)));
        assert!(
            !Decoding::default().fits("", (0, 0)),
            "unknown never matches"
        );
    }
}
