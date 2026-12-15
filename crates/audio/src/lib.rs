//! Sound in a session, independent of platform: Opus packets of a fixed length from captured
//! samples ([`Encoder`], and [`Capture`] for a microphone at any rate), back to samples for a device that runs on a clock of its own
//! ([`Playout`]), and a stream kept open on a device that comes and goes ([`KeepOpen`]). The apps
//! hold only the capture and the device.

mod capture;
mod device;
mod encoder;
#[cfg(feature = "cpal")]
mod output;
mod playout;

pub use capture::{Capture, MICROPHONE_BITRATE, MICROPHONE_CHANNELS};
pub use device::{Failed, KeepOpen};
pub use encoder::Encoder;
#[cfg(feature = "cpal")]
pub use output::DevicePlayout;
pub use playout::{Playout, PlayoutStats};

pub use macstream_proto::audio::{FRAME_SAMPLES, SAMPLE_RATE};
use rubato::{
    Async, FixedAsync, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

/// Sound from the Mac: stereo, at a bitrate where Opus is transparent for music.
pub const SOUND_CHANNELS: usize = 2;
pub const SOUND_BITRATE: u32 = 128_000;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("Opus: {0}")]
    Opus(#[from] opus::Error),
    #[error("could not make a resampler: {0}")]
    Resampler(#[from] rubato::ResamplerConstructionError),
    #[error("could not resample: {0}")]
    Resample(#[from] rubato::ResampleError),
    #[error("a resampler buffer has the wrong size: {0}")]
    Buffer(#[from] rubato::audioadapter_buffers::SizeError),
    #[error("{0} channels is not mono or stereo")]
    Channels(usize),
    #[cfg(feature = "cpal")]
    #[error("{0}")]
    Device(#[from] cpal::Error),
}

fn opus_channels(channels: usize) -> Result<opus::Channels, AudioError> {
    match channels {
        1 => Ok(opus::Channels::Mono),
        2 => Ok(opus::Channels::Stereo),
        other => Err(AudioError::Channels(other)),
    }
}

/// A resampler from `from` to `to` Hz in chunks of `chunk` frames in, whose ratio can move by
/// `max_relative` either way. Short sinc filters keep its delay under a millisecond.
fn resampler(
    from: u32,
    to: u32,
    max_relative: f64,
    chunk: usize,
    channels: usize,
) -> Result<Async<f32>, AudioError> {
    let parameters = SincInterpolationParameters::new(64, WindowFunction::BlackmanHarris2)
        .interpolation(SincInterpolationType::Linear);
    Ok(Async::<f32>::new_sinc(
        f64::from(to) / f64::from(from),
        max_relative,
        &parameters,
        chunk,
        channels,
        FixedAsync::Input,
    )?)
}

/// Microseconds of sound in `frames` samples per channel at `rate`.
fn frames_us(frames: usize, rate: u32) -> u64 {
    frames as u64 * 1_000_000 / u64::from(rate)
}
