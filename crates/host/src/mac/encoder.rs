//! Hardware HEVC or H.264 encoding with VideoToolbox, tuned for latency: real time, no frame
//! reordering, and keyframes only when the session asks for one.

use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use bytes::Bytes;
use macstream_net::{EncodedFrame, FrameSink};
use macstream_proto::control::Codec;
use objc2_core_foundation::{CFBoolean, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMClock, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::CVImageBuffer;
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_High_AutoLevel,
    kVTProfileLevel_HEVC_Main_AutoLevel, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use tracing::{debug, info, warn};

use super::cf::{dictionary, sample_attachment};
use crate::bitstream;

pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// What the session's output callback needs. Lives as long as the session.
struct Output {
    codec: Codec,
    frames: FrameSink,
}

pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    output: Arc<Output>,
}

// SAFETY: a compression session may be used from any thread; frames are submitted from the
// capture's serial queue only, and the session is torn down after capture stops.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

impl Encoder {
    /// Creates a hardware encoder, with low-latency rate control where the encoder supports it.
    pub fn new(config: &EncoderConfig, frames: FrameSink) -> Result<Self, String> {
        let mut failure = 0;
        for low_latency in [true, false] {
            match Self::create(config, frames.clone(), low_latency) {
                Ok(encoder) => {
                    info!(
                        codec = config.codec.name(),
                        width = config.width,
                        height = config.height,
                        fps = config.fps,
                        bitrate = config.bitrate,
                        low_latency,
                        "encoder ready"
                    );
                    return Ok(encoder);
                }
                Err(status) => {
                    debug!(
                        status,
                        low_latency,
                        codec = config.codec.name(),
                        "encoder creation failed"
                    );
                    failure = status;
                }
            }
        }
        Err(format!(
            "this Mac has no hardware {} encoder for {}x{} (VideoToolbox error {failure})",
            config.codec.name(),
            config.width,
            config.height
        ))
    }

    fn create(config: &EncoderConfig, frames: FrameSink, low_latency: bool) -> Result<Self, i32> {
        let (codec_type, profile) = match config.codec {
            // SAFETY: framework constants.
            Codec::Hevc => (kCMVideoCodecType_HEVC, unsafe {
                kVTProfileLevel_HEVC_Main_AutoLevel
            }),
            Codec::H264 => (kCMVideoCodecType_H264, unsafe {
                kVTProfileLevel_H264_High_AutoLevel
            }),
        };
        let yes: &CFType = CFBoolean::new(true);
        // SAFETY: framework constants.
        let (hardware, low_latency_key) = unsafe {
            (
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
            )
        };
        let specification = if low_latency {
            dictionary(&[(hardware, yes), (low_latency_key, yes)])
        } else {
            dictionary(&[(hardware, yes)])
        };
        let output = Arc::new(Output {
            codec: config.codec,
            frames,
        });
        let mut session: *mut VTCompressionSession = ptr::null_mut();
        // SAFETY: the callback's refcon is `output`, which the encoder keeps alive until the session
        // is invalidated in Drop.
        let status = unsafe {
            VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                codec_type,
                Some(specification.as_opaque()),
                None,
                None,
                Some(output_callback),
                Arc::as_ptr(&output).cast_mut().cast(),
                NonNull::from(&mut session),
            )
        };
        if status != 0 {
            return Err(status);
        }
        let session = NonNull::new(session).ok_or(-1)?;
        // SAFETY: VTCompressionSessionCreate returned a +1 reference.
        let session = unsafe { CFRetained::from_raw(session) };
        let encoder = Self { session, output };

        let no: &CFType = CFBoolean::new(false);
        let bitrate = CFNumber::new_i64(i64::from(config.bitrate));
        let fps = CFNumber::new_i32(config.fps as i32);
        // Keyframes come only on request: the client asks when it needs one.
        let unlimited = CFNumber::new_i32(0);
        // SAFETY: framework constants.
        unsafe {
            encoder.set(kVTCompressionPropertyKey_RealTime, yes, true)?;
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, no, true)?;
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, profile, false)?;
            encoder.set(kVTCompressionPropertyKey_AverageBitRate, &bitrate, true)?;
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, &fps, false)?;
            encoder.set(
                kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
                &fps,
                false,
            )?;
            encoder.set(
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                &unlimited,
                false,
            )?;
            encoder.set(
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                yes,
                false,
            )?;
        }
        // SAFETY: the session is valid.
        let status = unsafe { encoder.session.prepare_to_encode_frames() };
        if status != 0 {
            return Err(status);
        }
        Ok(encoder)
    }

    /// Sets a property; an optional one the encoder rejects is only logged.
    fn set(&self, key: &CFString, value: &CFType, required: bool) -> Result<(), i32> {
        let session: &CFType = &self.session;
        // SAFETY: the values match the documented types of these keys.
        let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
        match status {
            0 => Ok(()),
            status if required => Err(status),
            status => {
                debug!(property = %key, status, "encoder ignored an optional property");
                Ok(())
            }
        }
    }

    /// Encodes one captured frame, as a keyframe when the session asked for one.
    pub fn encode(&self, image: &CVImageBuffer, presentation: CMTime) {
        let keyframe = self.output.frames.take_keyframe_request();
        let properties = keyframe.then(|| {
            // SAFETY: framework constant.
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            dictionary(&[(key, CFBoolean::new(true))])
        });
        // SAFETY: the image buffer comes from the capture and is retained by VideoToolbox while
        // it is encoded.
        let status = unsafe {
            self.session.encode_frame(
                image,
                presentation,
                kCMTimeInvalid,
                properties
                    .as_deref()
                    .map(|properties| properties.as_opaque()),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            warn!(status, "could not encode a frame");
            self.output.frames.lost();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the session is valid; completing first delivers frames still in flight while
        // `output` is alive.
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
        }
    }
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    _frame_refcon: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: refcon is the `Output` the encoder keeps alive for the session's lifetime.
    let output = unsafe { &*refcon.cast::<Output>() };
    if status != 0 {
        warn!(status, "the encoder failed a frame");
        output.frames.lost();
        return;
    }
    // SAFETY: a null sample means the encoder dropped the frame.
    let Some(sample) = (unsafe { sample.as_ref() }) else {
        output.frames.lost();
        return;
    };
    match frame_from(output.codec, sample) {
        Ok(frame) => output.frames.push(frame),
        Err(error) => {
            warn!(%error, "could not convert an encoded frame");
            output.frames.lost();
        }
    }
}

fn frame_from(codec: Codec, sample: &CMSampleBuffer) -> Result<EncodedFrame, String> {
    // SAFETY: framework constant.
    let not_sync = sample_attachment(sample, unsafe { kCMSampleAttachmentKey_NotSync })
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .is_some_and(|value| value.as_bool());
    let keyframe = !not_sync;

    // SAFETY: an encoded sample buffer carries its bytes in a block buffer.
    let data = unsafe {
        let block = sample.data_buffer().ok_or("encoded frame has no data")?;
        let len = block.data_length();
        let mut data = vec![0u8; len];
        if len > 0 {
            let status =
                block.copy_data_bytes(0, len, NonNull::new_unchecked(data.as_mut_ptr().cast()));
            if status != 0 {
                return Err(format!("could not copy encoded bytes (error {status})"));
            }
        }
        data
    };
    // SAFETY: an encoded sample buffer has a format description.
    let format = unsafe { sample.format_description() }.ok_or("encoded frame has no format")?;
    let (length_size, parameter_sets) = parameter_sets(codec, &format, keyframe)?;
    let sets: Vec<&[u8]> = parameter_sets.iter().map(Vec::as_slice).collect();
    let mut annex_b = Vec::new();
    bitstream::to_annex_b(&data, length_size, &sets, &mut annex_b)
        .map_err(|error| error.to_string())?;
    // Captured frames are stamped on the host time clock with when the Mac's screen shows them,
    // so now on that clock less the stamp is how far encoding finished behind the Mac's own
    // screen. A frame can be encoded before its display time, which makes this negative.
    // SAFETY: the sample is valid; the clock calls and conversions are pure.
    let age = unsafe {
        CMClock::host_time_clock().time().seconds() - sample.presentation_time_stamp().seconds()
    };
    Ok(EncodedFrame {
        data: Bytes::from(annex_b),
        keyframe,
        // A stamp that is missing or absurd reads as no time at all.
        encode_us: if age.is_finite() {
            // The cast saturates at i32's range.
            (age * 1e6) as i32
        } else {
            0
        },
        encoded_at: std::time::Instant::now(),
    })
}

/// The NAL length prefix size, and the parameter sets when `keyframe`.
fn parameter_sets(
    codec: Codec,
    format: &CMFormatDescription,
    keyframe: bool,
) -> Result<(usize, Vec<Vec<u8>>), String> {
    let get = |index: usize,
               pointer: *mut *const u8,
               size: *mut usize,
               count: *mut usize,
               header: *mut c_int| {
        // SAFETY: every out-pointer is valid or null, as the functions allow.
        unsafe {
            match codec {
                Codec::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    format, index, pointer, size, count, header,
                ),
                Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format, index, pointer, size, count, header,
                ),
            }
        }
    };
    let mut count = 0usize;
    let mut header: c_int = 0;
    let status = get(0, ptr::null_mut(), ptr::null_mut(), &mut count, &mut header);
    if status != 0 {
        return Err(format!(
            "format description has no parameter sets (error {status})"
        ));
    }
    let mut sets = Vec::new();
    if keyframe {
        for index in 0..count {
            let mut pointer: *const u8 = ptr::null();
            let mut size = 0usize;
            let status = get(
                index,
                &mut pointer,
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if status != 0 || pointer.is_null() {
                return Err(format!(
                    "could not read parameter set {index} (error {status})"
                ));
            }
            // SAFETY: the pointer and size describe memory owned by `format`, alive here.
            sets.push(unsafe { std::slice::from_raw_parts(pointer, size) }.to_vec());
        }
    }
    Ok((usize::try_from(header).unwrap_or(4), sets))
}

#[cfg(test)]
mod tests {

    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    };

    use super::*;

    const WIDTH: usize = 640;
    const HEIGHT: usize = 360;
    const FRAMES: i64 = 60;
    const REQUESTED_KEYFRAME: usize = 30;

    /// A frame with a bar that moves, so every frame differs from the last.
    fn picture(index: usize) -> CFRetained<CVPixelBuffer> {
        let mut buffer: *mut CVPixelBuffer = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                WIDTH,
                HEIGHT,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                None,
                NonNull::from(&mut buffer),
            )
        };
        assert_eq!(status, 0);
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(buffer).unwrap()) };
        assert_eq!(
            unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) },
            0
        );
        for plane in 0..2 {
            let rows = CVPixelBufferGetHeightOfPlane(&buffer, plane);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
            let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
            let bytes = unsafe { std::slice::from_raw_parts_mut(base, rows * stride) };
            for (row, line) in bytes.chunks_mut(stride).enumerate() {
                for (column, byte) in line.iter_mut().enumerate() {
                    *byte = if plane == 1 {
                        128
                    } else if (column + index * 8) % WIDTH < 64 {
                        235
                    } else {
                        16 + ((row + column) % 200) as u8
                    };
                }
            }
        }
        unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
        buffer
    }

    fn nal_types(codec: Codec, data: &[u8]) -> Vec<u8> {
        data.windows(4)
            .filter(|window| window[..3] == [0, 0, 1])
            .map(|window| match codec {
                Codec::Hevc => (window[3] >> 1) & 0x3f,
                Codec::H264 => window[3] & 0x1f,
            })
            .collect()
    }

    /// Encodes a short clip on the hardware encoder. Set MACSTREAM_ENCODER_OUT to a directory to
    /// keep the Annex B streams for inspection with ffprobe.
    fn encode_clip(codec: Codec) {
        let (sink, mut received) = FrameSink::new(FRAMES as usize);
        let config = EncoderConfig {
            codec,
            width: WIDTH as u32,
            height: HEIGHT as u32,
            fps: 60,
            bitrate: 4_000_000,
        };
        let encoder = Encoder::new(&config, sink.clone()).unwrap();
        for index in 0..FRAMES {
            if index as usize == REQUESTED_KEYFRAME {
                sink.request_keyframe();
            }
            let image = picture(index as usize);
            encoder.encode(&image, unsafe { CMTime::new(index, 60) });
        }
        drop(encoder);

        let frames: Vec<EncodedFrame> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        assert_eq!(frames.len(), FRAMES as usize);
        let keyframes: Vec<usize> = (0..frames.len()).filter(|&i| frames[i].keyframe).collect();
        assert_eq!(keyframes, [0, REQUESTED_KEYFRAME]);
        let (parameter_sets, idr): (&[u8], &[u8]) = match codec {
            Codec::Hevc => (&[32, 33, 34], &[19, 20]),
            Codec::H264 => (&[7, 8], &[5]),
        };
        for (index, frame) in frames.iter().enumerate() {
            let types = nal_types(codec, &frame.data);
            let leads_with_sets = types.starts_with(parameter_sets);
            assert_eq!(leads_with_sets, frame.keyframe, "frame {index}: {types:?}");
            if frame.keyframe {
                assert!(types.iter().any(|kind| idr.contains(kind)), "{types:?}");
            }
        }
        if let Some(dir) = std::env::var_os("MACSTREAM_ENCODER_OUT") {
            let stream: Vec<u8> = frames
                .iter()
                .flat_map(|frame| frame.data.to_vec())
                .collect();
            let name = match codec {
                Codec::Hevc => "clip.h265",
                Codec::H264 => "clip.h264",
            };
            std::fs::write(std::path::Path::new(&dir).join(name), stream).unwrap();
        }
    }

    #[test]
    fn encodes_hevc_with_keyframes_on_request() {
        encode_clip(Codec::Hevc);
    }

    #[test]
    fn encodes_h264_with_keyframes_on_request() {
        encode_clip(Codec::H264);
    }
}
