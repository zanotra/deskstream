//! The Mac's sound, as ScreenCaptureKit captures it beside the screen, encoded into Opus packets
//! for the client.

use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use bytes::Bytes;
use macstream_audio::{Encoder, SAMPLE_RATE, SOUND_BITRATE, SOUND_CHANNELS};
use macstream_net::{AudioSink, EncodedAudio};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMClock, CMSampleBuffer,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use tracing::warn;

/// Room for the buffer list of a stereo capture: the list holds one buffer inline.
#[repr(C)]
struct StereoBufferList {
    list: AudioBufferList,
    second: AudioBuffer,
}

pub struct SoundEncoder {
    encoder: Encoder,
    sink: AudioSink,
    interleaved: Vec<f32>,
    /// A format the encoder cannot take was reported once already.
    refused: bool,
}

impl SoundEncoder {
    pub fn new(sink: AudioSink) -> Result<Self, String> {
        let encoder = Encoder::new(SOUND_CHANNELS, SOUND_BITRATE)
            .map_err(|error| format!("could not start the sound encoder: {error}"))?;
        Ok(Self {
            encoder,
            sink,
            interleaved: Vec::new(),
            refused: false,
        })
    }

    /// Encodes one block of captured sound and hands its whole packets to the session.
    pub fn encode(&mut self, sample: &CMSampleBuffer) {
        if self.sink.is_closed() {
            return;
        }
        // How long ago the block's first sample was captured, on the host time clock the capture
        // stamps it with.
        // SAFETY: the sample is valid for this callback; the clock calls are pure.
        let age = unsafe {
            CMClock::host_time_clock().time().seconds() - sample.presentation_time_stamp().seconds()
        };
        let now = Instant::now();
        let captured_at = Duration::try_from_secs_f64(age)
            .ok()
            .and_then(|age| now.checked_sub(age))
            .unwrap_or(now);
        if let Err(reason) = self.interleave(sample) {
            if !self.refused {
                warn!(%reason, "the Mac's sound is not sent");
                self.refused = true;
            }
            return;
        }
        let sink = &self.sink;
        let encoded = self
            .encoder
            .push(&self.interleaved, captured_at, |data, captured_at| {
                sink.push(EncodedAudio {
                    data: Bytes::copy_from_slice(data),
                    captured_at,
                });
            });
        if let Err(error) = encoded {
            warn!(%error, "could not encode the Mac's sound");
        }
    }

    /// Copies the block into `interleaved` as stereo float samples at the encoder's rate.
    fn interleave(&mut self, sample: &CMSampleBuffer) -> Result<(), String> {
        let format = format(sample)?;
        let float = format.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        if format.mFormatID != kAudioFormatLinearPCM
            || !float
            || format.mBitsPerChannel != 32
            || format.mSampleRate != f64::from(SAMPLE_RATE)
            || !(1..=2).contains(&format.mChannelsPerFrame)
        {
            return Err(format!(
                "ScreenCaptureKit sent {} Hz, {} channels, {} bits, flags {:#x}",
                format.mSampleRate,
                format.mChannelsPerFrame,
                format.mBitsPerChannel,
                format.mFormatFlags
            ));
        }
        let channels = format.mChannelsPerFrame as usize;
        let planar = format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
        // SAFETY: an audio sample buffer; the list has room for two buffers and the block
        // buffer that backs them stays retained while they are read.
        unsafe {
            let mut list: StereoBufferList = std::mem::zeroed();
            let mut block: *mut CMBlockBuffer = ptr::null_mut();
            let status = sample.audio_buffer_list_with_retained_block_buffer(
                ptr::null_mut(),
                // From the whole list, so Core Media may write the second buffer too.
                ptr::from_mut(&mut list).cast::<AudioBufferList>(),
                size_of::<StereoBufferList>(),
                None,
                None,
                kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
                &mut block,
            );
            if status != 0 {
                return Err(format!("could not read a sound block ({status})"));
            }
            let _block = NonNull::new(block).map(|block| CFRetained::from_raw(block));
            let buffers = [list.list.mBuffers[0], list.second];
            let used = &buffers[..list.list.mNumberBuffers.min(2) as usize];
            let plane = |buffer: &AudioBuffer| -> &[f32] {
                if buffer.mData.is_null() {
                    return &[];
                }
                std::slice::from_raw_parts(
                    buffer.mData.cast::<f32>(),
                    buffer.mDataByteSize as usize / 4,
                )
            };
            self.interleaved.clear();
            match (planar, channels, used) {
                (true, 2, [left, right]) => {
                    for (left, right) in plane(left).iter().zip(plane(right)) {
                        self.interleaved.extend_from_slice(&[*left, *right]);
                    }
                }
                (_, 1, [mono]) => {
                    for value in plane(mono) {
                        self.interleaved.extend_from_slice(&[*value, *value]);
                    }
                }
                (false, 2, [both]) => self.interleaved.extend_from_slice(plane(both)),
                _ => {
                    return Err(format!(
                        "ScreenCaptureKit sent {} buffers for {channels} channels",
                        used.len()
                    ));
                }
            }
        }
        Ok(())
    }
}

fn format(sample: &CMSampleBuffer) -> Result<AudioStreamBasicDescription, String> {
    // SAFETY: the description belongs to the sample, which outlives this read.
    unsafe {
        let description = sample
            .format_description()
            .ok_or("a sound block without a format")?;
        CMAudioFormatDescriptionGetStreamBasicDescription(&description)
            .as_ref()
            .copied()
            .ok_or_else(|| "a sound block whose format is not audio".to_owned())
    }
}
