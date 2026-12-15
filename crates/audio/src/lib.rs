//! Sound in a session, independent of platform: Opus packets of a fixed length from captured
//! samples ([`Encoder`]), and back to samples for a device that runs on a clock of its own
//! ([`Playout`]). The apps hold only the capture and the device.

mod encoder;
mod playout;

pub use encoder::Encoder;
pub use playout::{Playout, PlayoutStats};

pub use macstream_proto::audio::{FRAME_SAMPLES, SAMPLE_RATE};

/// Sound from the Mac: stereo, at a bitrate where Opus is transparent for music.
pub const SOUND_CHANNELS: usize = 2;
pub const SOUND_BITRATE: u32 = 128_000;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("Opus: {0}")]
    Opus(#[from] opus::Error),
    #[error("could not make a resampler: {0}")]
    Resampler(#[from] rubato::ResamplerConstructionError),
    #[error("{0} channels is not mono or stereo")]
    Channels(usize),
}

fn opus_channels(channels: usize) -> Result<opus::Channels, AudioError> {
    match channels {
        1 => Ok(opus::Channels::Mono),
        2 => Ok(opus::Channels::Stereo),
        other => Err(AudioError::Channels(other)),
    }
}

/// Microseconds of sound in `frames` samples per channel at `rate`.
fn frames_us(frames: usize, rate: u32) -> u64 {
    frames as u64 * 1_000_000 / u64::from(rate)
}
