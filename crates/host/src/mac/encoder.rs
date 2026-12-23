//! VideoToolbox handles HEVC and ordinary H.264. High-rate H.264 uses CPU slices
//! when a single stream exceeds the hardware pixel budget. Both deliver Annex B
//! without reordering and start a new prediction chain on request.

mod software;

use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use bytes::Bytes;
use deskstream_net::{EncodedFrame, FrameSink};
use deskstream_proto::control::{Codec, VideoFormat};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMClock, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{CVImageBuffer, CVPixelBufferGetPixelFormatType};
use objc2_video_toolbox::{
    VTCompressionSession, VTCopySupportedPropertyDictionaryForEncoder, VTEncodeInfoFlags,
    VTSessionSetProperty, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTPropertySupportedValueListKey,
    kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use tracing::{debug, info, warn};

use super::cf::{dictionary, sample_attachment};
use crate::bitstream;

/// NV12 with video-range luma: what ScreenCaptureKit subsamples to, for 4:2:0 formats.
const PIXEL_FORMAT_420V: u32 = u32::from_be_bytes(*b"420v");
/// Full-range 10-bit 4:4:4 in two planes, which ScreenCaptureKit makes from the display's RGB
/// without subsampling and the 10-bit 4:4:4 encoder takes as it is.
const PIXEL_FORMAT_XF44: u32 = u32::from_be_bytes(*b"xf44");

/// VideoToolbox's name for the profile that encodes `format`, when this host encodes it at all.
/// The 4:4:4 one appears in the encoder's list of supported profiles but the SDK exports no
/// constant for it.
///
/// 8-bit 4:4:4 stays off. The M5 Pro's encoder keeps it 4:4:4 only when given 8-bit 4:4:4
/// pictures, which the capture cannot make, and given full-range ones (444f) at 2560x1440 it hung
/// and panicked macOS 26.7.3 (a DART fault in dart-ave0). Test it at every size a session uses
/// before turning it on.
fn profile_name(format: VideoFormat) -> Option<&'static str> {
    match format {
        VideoFormat::H264 => Some("H264_High_AutoLevel"),
        VideoFormat::HevcMain => Some("HEVC_Main_AutoLevel"),
        VideoFormat::HevcMain444 => None,
        VideoFormat::HevcMain444_10 => Some("HEVC_Main44410_AutoLevel"),
    }
}

/// The pixel format to capture for `format`, and the only one its encoder is ever given: each
/// profile gets only the input it was tested with, since an untested pairing can hang the
/// hardware encoder.
pub fn capture_pixel_format(format: VideoFormat) -> u32 {
    if format.full_chroma() {
        PIXEL_FORMAT_XF44
    } else {
        PIXEL_FORMAT_420V
    }
}

fn codec_type(codec: Codec) -> u32 {
    match codec {
        Codec::Hevc => kCMVideoCodecType_HEVC,
        Codec::H264 => kCMVideoCodecType_H264,
    }
}

/// The hardware encoder's specification, with or without low-latency rate control.
fn specification(low_latency: bool) -> CFRetained<CFDictionary<CFString, CFType>> {
    let yes: &CFType = CFBoolean::new(true);
    // SAFETY: framework constants.
    let (hardware, low_latency_key) = unsafe {
        (
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
        )
    };
    if low_latency {
        dictionary(&[(hardware, yes), (low_latency_key, yes)])
    } else {
        dictionary(&[(hardware, yes)])
    }
}

/// The profiles the hardware encoder for `codec` lists. Asked without low-latency rate control:
/// VideoToolbox answers every low-latency question in a process for the codec of the first one,
/// so asking for HEVC and then H.264 lists HEVC's profiles twice. [`Encoder::new`] opens without
/// low latency when it is not offered, so any profile listed here opens either way.
fn supported_profiles(codec: Codec) -> Vec<String> {
    let specification = specification(false);
    let mut properties: *const CFDictionary = ptr::null();
    // SAFETY: the out-pointer is valid; a successful call returns a +1 dictionary.
    let status = unsafe {
        VTCopySupportedPropertyDictionaryForEncoder(
            1920,
            1080,
            codec_type(codec),
            Some(specification.as_opaque()),
            ptr::null_mut(),
            &mut properties,
        )
    };
    let Some(properties) = NonNull::new(properties.cast_mut()) else {
        debug!(status, codec = codec.name(), "no hardware encoder");
        return Vec::new();
    };
    // SAFETY: the copy is ours. It maps property names to dictionaries describing them, and the
    // profile's lists the names of the profiles as strings.
    unsafe {
        let properties: CFRetained<CFDictionary> = CFRetained::from_raw(properties);
        properties
            .cast_unchecked::<CFString, CFType>()
            .get(kVTCompressionPropertyKey_ProfileLevel)
            .and_then(|entry| entry.downcast::<CFDictionary>().ok())
            .and_then(|entry| {
                entry
                    .cast_unchecked::<CFString, CFType>()
                    .get(kVTPropertySupportedValueListKey)
            })
            .and_then(|list| list.downcast::<CFArray>().ok())
            .map(|list| {
                list.cast_unchecked::<CFString>()
                    .iter()
                    .map(|profile| profile.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The formats this Mac's hardware encoders offer.
pub fn supported_formats() -> Vec<VideoFormat> {
    let hevc = supported_profiles(Codec::Hevc);
    let h264 = supported_profiles(Codec::H264);
    VideoFormat::ALL
        .into_iter()
        .filter(|&format| {
            let profiles = match format.codec() {
                Codec::Hevc => &hevc,
                Codec::H264 => &h264,
            };
            profile_name(format).is_some_and(|name| profiles.iter().any(|profile| profile == name))
        })
        .collect()
}

pub struct EncoderConfig {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// What the session's output callback needs. Lives as long as the session.
struct Output {
    codec: Codec,
    frames: FrameSink,
    /// The bitrate for the stream's size and frame rate, in bits per second.
    bitrate: AtomicU32,
    /// Whether a frame came out, which fixes the level the stream declares.
    began: AtomicBool,
    /// What the encoder actually produces, read from its first keyframe.
    shape: std::sync::OnceLock<StreamShape>,
}

impl Output {
    /// The bitrate for the stream, and what the session may spend of it now.
    fn bitrates(&self) -> (u32, u32) {
        let configured = self.bitrate.load(Ordering::Relaxed);
        (configured, self.frames.bitrate(configured))
    }
}

/// The profile, chroma and depth an HEVC stream declares in its parameter sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamShape {
    /// `general_profile_idc`: 1 Main, 2 Main 10, 4 range extensions (4:4:4 among them).
    pub profile: u8,
    /// `chroma_format_idc`: 1 for 4:2:0, 3 for 4:4:4.
    pub chroma: u8,
    pub bit_depth: u8,
}

/// Reads the shape from the format description's hvcC record (ISO/IEC 14496-15), whose fixed
/// header holds the profile at byte 1, the chroma format at 16 and the luma depth less 8 at 17.
fn stream_shape(format: &CMFormatDescription) -> Option<StreamShape> {
    // SAFETY: framework constant; the atoms extension maps atom names to their bytes.
    let atoms =
        unsafe { format.extension(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms) }?
            .downcast::<CFDictionary>()
            .ok()?;
    // SAFETY: as above.
    let hvcc = unsafe { atoms.cast_unchecked::<CFString, CFType>() }
        .get(&CFString::from_static_str("hvcC"))?
        .downcast::<CFData>()
        .ok()?
        .to_vec();
    (hvcc.len() > 17).then(|| StreamShape {
        profile: hvcc[1] & 0x1f,
        chroma: hvcc[16] & 0x03,
        bit_depth: 8 + (hvcc[17] & 0x07),
    })
}

pub enum Encoder {
    Hardware(VideoToolbox),
    Software(software::X264),
}

impl Encoder {
    pub fn new(config: &EncoderConfig, frames: FrameSink) -> Result<Self, String> {
        if crate::sizing::mac_uses_x264((config.width, config.height), config.fps, config.format) {
            return software::X264::new(config, frames).map(Self::Software);
        }
        VideoToolbox::new(config, frames).map(Self::Hardware)
    }

    pub fn encode(&self, image: &CVImageBuffer, presentation: CMTime) {
        match self {
            Self::Hardware(encoder) => encoder.encode(image, presentation),
            Self::Software(encoder) => encoder.encode(image, presentation),
        }
    }

    /// Goes on at `fps` and `bitrate` without a keyframe or a gap in the stream. On an error it
    /// goes on as it was, and only a new encoder can take them.
    pub fn change_rate(&self, fps: u32, bitrate: u32) -> Result<(), String> {
        match self {
            Self::Hardware(encoder) => encoder.change_rate(fps, bitrate),
            Self::Software(_) => Err("x264 keeps the frame rate it opened with".to_owned()),
        }
    }

    pub fn finish(&self) {
        // Software slices finish before encode returns.
        if let Self::Hardware(encoder) = self {
            encoder.finish();
        }
    }
}

pub struct VideoToolbox {
    session: CFRetained<VTCompressionSession>,
    output: Arc<Output>,
    /// The pixel format every picture handed to the session has.
    pixel_format: u32,
    /// The bitrate it was last given, in bits per second.
    given: AtomicU32,
    /// The highest frame rate it takes while it runs, 0 when it takes no other. The level in its
    /// parameter sets is the one for the rate it encoded its first frame at, and stays when the
    /// rate rises, so a higher rate would exceed the level the stream declares.
    top_fps: AtomicU32,
}

fn fourcc(code: u32) -> String {
    String::from_utf8_lossy(&code.to_be_bytes()).into_owned()
}

// SAFETY: a compression session may be used from any thread; frames are submitted from the
// capture's serial queue only, and the session is torn down after capture stops.
unsafe impl Send for VideoToolbox {}
unsafe impl Sync for VideoToolbox {}

impl VideoToolbox {
    /// Creates a hardware encoder, with low-latency rate control where the encoder supports it.
    pub fn new(config: &EncoderConfig, frames: FrameSink) -> Result<Self, String> {
        let profile = profile_name(config.format)
            .ok_or_else(|| format!("this host does not encode {}", config.format.name()))?;
        let mut failure = 0;
        for low_latency in [true, false] {
            match Self::create(config, profile, frames.clone(), low_latency) {
                Ok(encoder) => {
                    info!(
                        format = config.format.name(),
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
                        format = config.format.name(),
                        "encoder creation failed"
                    );
                    failure = status;
                }
            }
        }
        Err(format!(
            "this Mac has no hardware {} encoder for {}x{} (VideoToolbox error {failure})",
            config.format.name(),
            config.width,
            config.height
        ))
    }

    fn create(
        config: &EncoderConfig,
        profile: &'static str,
        frames: FrameSink,
        low_latency: bool,
    ) -> Result<Self, i32> {
        let codec = config.format.codec();
        let profile = CFString::from_static_str(profile);
        let yes: &CFType = CFBoolean::new(true);
        let specification = specification(low_latency);
        let output = Arc::new(Output {
            codec,
            frames,
            bitrate: AtomicU32::new(config.bitrate),
            began: AtomicBool::new(false),
            shape: std::sync::OnceLock::new(),
        });
        let mut session: *mut VTCompressionSession = ptr::null_mut();
        // SAFETY: the callback's refcon is `output`, which the encoder keeps alive until the session
        // is invalidated in Drop.
        let status = unsafe {
            VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                codec_type(codec),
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
        let encoder = Self {
            session,
            output,
            pixel_format: capture_pixel_format(config.format),
            given: AtomicU32::new(config.bitrate),
            // Measured with low-latency rate control only.
            top_fps: AtomicU32::new(if low_latency { config.fps } else { 0 }),
        };

        let no: &CFType = CFBoolean::new(false);
        let fps = CFNumber::new_i32(config.fps as i32);
        // Keyframes come only on request: the client asks when it needs one.
        let unlimited = CFNumber::new_i32(0);
        // SAFETY: framework constants.
        unsafe {
            encoder.set(kVTCompressionPropertyKey_RealTime, yes, true)?;
            encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, no, true)?;
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, &profile, true)?;
            encoder.set_bitrate(config.bitrate)?;
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, &fps, false)?;
            encoder.set(
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                &unlimited,
                false,
            )?;
            // Low-latency rate control refuses these two (-12900) and runs as fast as it can
            // anyway; the ordinary rate control this falls back to takes them.
            if !low_latency {
                encoder.set(
                    kVTCompressionPropertyKey_MaximumRealTimeFrameRate,
                    &fps,
                    false,
                )?;
                encoder.set(
                    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                    yes,
                    false,
                )?;
            }
        }
        // SAFETY: the session is valid.
        let status = unsafe { encoder.session.prepare_to_encode_frames() };
        if status != 0 {
            return Err(status);
        }
        Ok(encoder)
    }

    fn change_rate(&self, fps: u32, bitrate: u32) -> Result<(), String> {
        let top = self.top_fps.load(Ordering::Relaxed);
        if fps > top {
            return Err(format!("the encoder takes {top} fps at most while it runs"));
        }
        // SAFETY: framework constant.
        let key = unsafe { kVTCompressionPropertyKey_ExpectedFrameRate };
        self.set(key, &CFNumber::new_i32(fps as i32), true)
            .map_err(|status| format!("the encoder refused {fps} fps (error {status})"))?;
        if !self.output.began.load(Ordering::Acquire) {
            self.top_fps.store(fps, Ordering::Relaxed);
        }
        // The next frame gives it to the session, from the only thread that sets the bitrate.
        self.output.bitrate.store(bitrate, Ordering::Relaxed);
        info!(fps, bitrate, "the encoder's rate changed");
        Ok(())
    }

    fn set_bitrate(&self, bitrate: u32) -> Result<(), i32> {
        let bitrate = CFNumber::new_i64(i64::from(bitrate));
        // SAFETY: framework constant.
        let key = unsafe { kVTCompressionPropertyKey_AverageBitRate };
        self.set(key, &bitrate, true)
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
        let pixel_format = CVPixelBufferGetPixelFormatType(image);
        if pixel_format != self.pixel_format {
            warn!(
                given = fourcc(pixel_format),
                expected = fourcc(self.pixel_format),
                "not encoding a frame in a pixel format the encoder was not tested with"
            );
            self.output.frames.lost();
            return;
        }
        let (_, bitrate) = self.output.bitrates();
        // Frames come from one queue, so nothing else changes it in between.
        if self.given.swap(bitrate, Ordering::Relaxed) != bitrate
            && let Err(status) = self.set_bitrate(bitrate)
        {
            warn!(status, bitrate, "the encoder did not take the new bitrate");
        }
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
                // Only a flag for the callback, never followed.
                ptr::without_provenance_mut(usize::from(keyframe)),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            warn!(status, "could not encode a frame");
            self.output.frames.lost();
        }
    }
}

impl VideoToolbox {
    /// Hands every frame still being encoded to the sink, so they arrive before any frame of an
    /// encoder that replaces this one.
    pub fn finish(&self) {
        // SAFETY: the session is valid until Drop.
        unsafe { self.session.complete_frames(kCMTimeInvalid) };
    }
}

impl Drop for VideoToolbox {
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
    keyframe_wanted: *mut c_void,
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
    // SAFETY: a null sample means the encoder dropped the frame, which it does before encoding it.
    let Some(sample) = (unsafe { sample.as_ref() }) else {
        // Held to less than its bitrate, it goes on without: a keyframe is what the link has the
        // least room for, and it would leave out more frames to make up for one.
        let (configured, bitrate) = output.bitrates();
        if bitrate < configured && keyframe_wanted.is_null() {
            output.frames.skipped();
        } else {
            output.frames.lost();
        }
        return;
    };
    output.began.store(true, Ordering::Release);
    match frame_from(output, sample) {
        Ok(frame) => output.frames.push(frame),
        Err(error) => {
            warn!(%error, "could not convert an encoded frame");
            output.frames.lost();
        }
    }
}

fn frame_from(output: &Output, sample: &CMSampleBuffer) -> Result<EncodedFrame, String> {
    let codec = output.codec;
    // SAFETY: framework constant.
    let not_sync = sample_attachment(sample, unsafe { kCMSampleAttachmentKey_NotSync })
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .is_some_and(|value| value.as_bool());
    let keyframe = !not_sync;

    // SAFETY: an encoded sample buffer has a format description and a data buffer.
    let format = unsafe { sample.format_description() }.ok_or("encoded frame has no format")?;
    if keyframe
        && codec == Codec::Hevc
        && output.shape.get().is_none()
        && let Some(shape) = stream_shape(&format)
    {
        info!(
            profile = shape.profile,
            chroma = shape.chroma,
            bit_depth = shape.bit_depth,
            "the encoder's stream"
        );
        let _ = output.shape.set(shape);
    }
    let (length_size, sets) = parameter_sets(codec, &format, keyframe)?;
    let block = unsafe { sample.data_buffer() }.ok_or("encoded frame has no data")?;
    let len = unsafe { block.data_length() };
    let annex_b = if length_size == 4 {
        let prefix_len: usize = sets.iter().map(|set| set.len() + 4).sum();
        let mut annex_b = Vec::with_capacity(prefix_len + len);
        bitstream::write_parameter_sets(&sets, &mut annex_b);
        copy_block_into(&block, len, &mut annex_b)?;
        bitstream::convert_4byte_in_place(&mut annex_b[prefix_len..])
            .map_err(|error| error.to_string())?;
        annex_b
    } else {
        let mut data = Vec::with_capacity(len);
        copy_block_into(&block, len, &mut data)?;
        let mut annex_b = Vec::new();
        bitstream::to_annex_b(&data, length_size, &sets, &mut annex_b)
            .map_err(|error| error.to_string())?;
        annex_b
    };
    // SAFETY: the sample is valid throughout the callback.
    let presentation = unsafe { sample.presentation_time_stamp() };
    Ok(encoded_frame(
        codec,
        Bytes::from(annex_b),
        keyframe,
        presentation,
    ))
}

fn encoded_frame(codec: Codec, data: Bytes, keyframe: bool, presentation: CMTime) -> EncodedFrame {
    // The display stamp can be in the future. Both backends use the same host clock.
    // SAFETY: clock access and time conversions have no preconditions.
    let age = unsafe { CMClock::host_time_clock().time().seconds() - presentation.seconds() };
    EncodedFrame {
        codec,
        data,
        keyframe,
        encode_us: if age.is_finite() {
            (age * 1e6) as i32
        } else {
            0
        },
        encoded_at: std::time::Instant::now(),
    }
}

/// Appends `len` bytes from `block` directly into `out`'s spare capacity without zero-filling.
fn copy_block_into(
    block: &objc2_core_media::CMBlockBuffer,
    len: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if len == 0 {
        return Ok(());
    }
    out.reserve(len);
    let prev = out.len();
    // SAFETY: `out.reserve(len)` ensures at least `len` bytes of spare capacity, and
    // `copy_data_bytes` initializes all `len` bytes when it returns 0.
    unsafe {
        let status = block.copy_data_bytes(
            0,
            len,
            NonNull::new_unchecked(out.spare_capacity_mut().as_mut_ptr().cast()),
        );
        if status != 0 {
            return Err(format!("could not copy encoded bytes (error {status})"));
        }
        out.set_len(prev + len);
    }
    Ok(())
}

/// The NAL length prefix size, and the parameter sets borrowed from `format` when `keyframe`.
fn parameter_sets(
    codec: Codec,
    format: &CMFormatDescription,
    keyframe: bool,
) -> Result<(usize, Vec<&[u8]>), String> {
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
        sets.reserve(count);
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
            // SAFETY: the pointer and size describe memory owned by `format`, alive for `'a`.
            sets.push(unsafe { std::slice::from_raw_parts(pointer, size) });
        }
    }
    Ok((usize::try_from(header).unwrap_or(4), sets))
}

#[cfg(test)]
mod tests {
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress,
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
        kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_sRGB,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferIOSurfacePropertiesKey,
        kCVPixelFormatType_32BGRA,
    };
    use objc2_video_toolbox::{
        VTPixelTransferSession, kVTPixelTransferPropertyKey_DestinationColorPrimaries,
        kVTPixelTransferPropertyKey_DestinationTransferFunction,
        kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
    };

    use super::*;

    /// The size of the clips every test run encodes.
    const SMALL: (usize, usize) = (640, 360);
    const FRAMES: i64 = 60;
    const REQUESTED_KEYFRAME: usize = 30;

    /// A 5x7 font for the letters of the test pattern, one row of five bits per byte.
    const GLYPHS: [[u8; 7]; 4] = [
        [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
    ];
    /// Text and background colours that differ mostly in chroma, which 4:2:0 smears.
    const COLOURS: [([u8; 3], [u8; 3]); 6] = [
        ([255, 0, 0], [0, 0, 255]),
        ([0, 200, 0], [200, 0, 200]),
        ([255, 255, 0], [90, 0, 160]),
        ([255, 255, 255], [200, 0, 0]),
        ([0, 255, 255], [160, 40, 0]),
        ([255, 120, 0], [0, 110, 255]),
    ];

    /// Rows of one-pixel-stroke coloured letters, as RGBA, with a bar that moves so every frame
    /// differs from the last. The decoder test on the PC compares its pictures with this.
    fn pattern(width: usize, height: usize, index: usize) -> Vec<u8> {
        let mut rgba = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let (cell_x, cell_y) = (x / 6, y / 9);
                let (text, background) = COLOURS[(cell_x / 8 + cell_y) % COLOURS.len()];
                let glyph = GLYPHS[(cell_x + cell_y) % GLYPHS.len()];
                let (gx, gy) = (x % 6, y % 9);
                let ink = gx < 5 && (1..8).contains(&gy) && glyph[gy - 1] & (0x10 >> gx) != 0;
                let moving = (x + index * 8) % width < 16;
                let colour = if moving {
                    [128, 128, 128]
                } else if ink {
                    text
                } else {
                    background
                };
                rgba[(y * width + x) * 4..][..4]
                    .copy_from_slice(&[colour[0], colour[1], colour[2], 255]);
            }
        }
        rgba
    }

    fn pixel_buffer(width: usize, height: usize, pixel_format: u32) -> CFRetained<CVPixelBuffer> {
        let empty = CFDictionary::<CFString, CFType>::empty();
        // SAFETY: framework constant.
        let key = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
        // IOSurface backing lets VideoToolbox convert and encode it on the GPU.
        let attributes = dictionary(&[(key, &*empty)]);
        let mut buffer: *mut CVPixelBuffer = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                width,
                height,
                pixel_format,
                Some(attributes.as_opaque()),
                NonNull::from(&mut buffer),
            )
        };
        assert_eq!(status, 0);
        unsafe { CFRetained::from_raw(NonNull::new(buffer).unwrap()) }
    }

    /// The pattern in the pixel format the capture delivers for `format`, converted the way
    /// ScreenCaptureKit converts the display: BT.709 matrix, sRGB transfer.
    fn captured(
        format: VideoFormat,
        (width, height): (usize, usize),
        index: usize,
    ) -> CFRetained<CVPixelBuffer> {
        let rgba = pattern(width, height, index);
        let bgra = pixel_buffer(width, height, kCVPixelFormatType_32BGRA);
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&bgra, CVPixelBufferLockFlags(0)),
                0
            );
            let stride = CVPixelBufferGetBytesPerRow(&bgra);
            let base = CVPixelBufferGetBaseAddress(&bgra).cast::<u8>();
            let bytes = std::slice::from_raw_parts_mut(base, stride * height);
            for y in 0..height {
                for x in 0..width {
                    let from = &rgba[(y * width + x) * 4..][..4];
                    bytes[y * stride + x * 4..][..4]
                        .copy_from_slice(&[from[2], from[1], from[0], from[3]]);
                }
            }
            CVPixelBufferUnlockBaseAddress(&bgra, CVPixelBufferLockFlags(0));
        }
        let converted = pixel_buffer(width, height, capture_pixel_format(format));
        let mut session: *mut VTPixelTransferSession = ptr::null_mut();
        unsafe {
            assert_eq!(
                VTPixelTransferSession::create(None, NonNull::from(&mut session)),
                0
            );
            let session = CFRetained::from_raw(NonNull::new(session).unwrap());
            let target: &CFType = &session;
            for (key, value) in [
                (
                    kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
                (
                    kVTPixelTransferPropertyKey_DestinationColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kVTPixelTransferPropertyKey_DestinationTransferFunction,
                    kCVImageBufferTransferFunction_sRGB,
                ),
            ] {
                assert_eq!(VTSessionSetProperty(target, key, Some(value)), 0);
            }
            assert_eq!(session.transfer_image(&bgra, &converted), 0);
            session.invalidate();
        }
        converted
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

    /// Encodes a short clip of the pattern on the hardware encoder at a session's bitrate. Set
    /// DESKSTREAM_ENCODER_OUT to a directory to keep the Annex B stream and the pattern's frames as
    /// raw RGBA, for the decoder test on the PC.
    fn encode_clip(format: VideoFormat, size: (usize, usize)) -> Option<StreamShape> {
        let codec = format.codec();
        let (sink, mut received) = FrameSink::new(FRAMES as usize);
        let (width, height) = (size.0 as u32, size.1 as u32);
        let config = EncoderConfig {
            format,
            width,
            height,
            fps: 60,
            bitrate: crate::sizing::bitrate((width, height), 60, format),
        };
        let encoder = VideoToolbox::new(&config, sink.clone()).unwrap();
        for index in 0..FRAMES {
            if index as usize == REQUESTED_KEYFRAME {
                sink.request_keyframe();
            }
            let image = captured(format, size, index as usize);
            encoder.encode(&image, unsafe { CMTime::new(index, 60) });
        }
        let shape = encoder.output.shape.get().copied();
        drop(encoder);

        let frames: Vec<EncodedFrame> = std::iter::from_fn(|| received.try_recv()).collect();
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
        if let Some(dir) = std::env::var_os("DESKSTREAM_ENCODER_OUT") {
            let dir = std::path::Path::new(&dir);
            let stream: Vec<u8> = frames
                .iter()
                .flat_map(|frame| frame.data.to_vec())
                .collect();
            let extension = match codec {
                Codec::Hevc => "h265",
                Codec::H264 => "h264",
            };
            let name = format!("{}-{width}x{height}", format.id());
            std::fs::write(dir.join(format!("{name}.{extension}")), stream).unwrap();
            // Beyond the small size, the first two frames: enough for the decoder test, which
            // compares as many as there are, without gigabytes of RGBA.
            let kept = if size == SMALL { FRAMES as usize } else { 2 };
            let source: Vec<u8> = (0..kept)
                .flat_map(|index| pattern(size.0, size.1, index))
                .collect();
            std::fs::write(dir.join(format!("pattern-{width}x{height}.rgba")), source).unwrap();
        }
        shape
    }

    /// Each codec's question answers for that codec, whatever the process asked or opened before,
    /// and while a low-latency session of either codec is open.
    #[test]
    fn the_mac_offers_hevc_and_h264() {
        for open in [VideoFormat::H264, VideoFormat::HevcMain] {
            let (sink, _received) = FrameSink::new(1);
            let config = EncoderConfig {
                format: open,
                width: SMALL.0 as u32,
                height: SMALL.1 as u32,
                fps: 60,
                bitrate: 2_000_000,
            };
            let _encoder = Encoder::new(&config, sink).unwrap();
            let formats = supported_formats();
            assert!(
                formats.contains(&VideoFormat::HevcMain) && formats.contains(&VideoFormat::H264),
                "{formats:?} with {} open",
                open.name()
            );
            assert!(!formats.contains(&VideoFormat::HevcMain444));
        }
    }

    #[test]
    fn encodes_hevc_444_10_bit() {
        let shape = encode_clip(VideoFormat::HevcMain444_10, SMALL);
        assert_eq!(
            shape,
            Some(StreamShape {
                profile: 4,
                chroma: 3,
                bit_depth: 10
            })
        );
    }

    #[test]
    fn encodes_hevc_420() {
        let shape = encode_clip(VideoFormat::HevcMain, SMALL);
        assert_eq!(
            shape,
            Some(StreamShape {
                profile: 1,
                chroma: 1,
                bit_depth: 8
            })
        );
    }

    #[test]
    fn high_rate_h264_delivers_each_frame_and_recovers_with_headers() {
        let (width, height, fps) = (3840, 2160, 120);
        let format = VideoFormat::H264;
        let (sink, mut received) = FrameSink::new(2);
        sink.begin_stream(width, height);
        let config = EncoderConfig {
            width,
            height,
            fps,
            format,
            bitrate: crate::sizing::bitrate((width, height), fps, format),
        };
        let encoder = Encoder::new(&config, sink).unwrap();
        let image = captured(format, (width as usize, height as usize), 0);
        let wrong = captured(format, SMALL, 0);
        for index in 0..4 {
            // An unexpected capture size must never be read at the configured dimensions.
            encoder.encode(if index == 2 { &wrong } else { &image }, unsafe {
                CMTime::new(index, 120)
            });
            if index == 2 {
                assert!(received.try_recv().is_none());
                continue;
            }
            let frame = received.try_recv().unwrap();
            assert_eq!(frame.codec, Codec::H264);
            assert_eq!(frame.keyframe, index != 1);
            let types = nal_types(frame.codec, &frame.data);
            if frame.keyframe {
                assert!(
                    types.starts_with(&[7, 8]) && types.contains(&5),
                    "{types:?}"
                );
            } else {
                assert!(types.contains(&1), "{types:?}");
            }
        }
        encoder.finish();
        assert!(received.try_recv().is_none());
    }

    #[test]
    fn encodes_h264_with_keyframes_on_request() {
        encode_clip(VideoFormat::H264, SMALL);
    }

    /// A busy grey picture in the pixel format of `format`: blocks of noise, `amplitude` of 255
    /// strong, that all change with every frame.
    fn busy(
        format: VideoFormat,
        (width, height): (usize, usize),
        index: u32,
        amplitude: u32,
    ) -> CFRetained<CVPixelBuffer> {
        const BLOCK: usize = 4;
        let buffer = pixel_buffer(width, height, capture_pixel_format(format));
        let columns = width / BLOCK;
        let mut noise = index.wrapping_mul(0x9e37_79b9) | 1;
        let blocks: Vec<u8> = (0..height / BLOCK * columns)
            .map(|_| {
                noise ^= noise << 13;
                noise ^= noise >> 17;
                noise ^= noise << 5;
                (128 - amplitude / 2 + noise % amplitude) as u8
            })
            .collect();
        // Two bytes a sample at 10 bits, in the high bits, and one at 8. Chroma has two samples
        // a pixel, or as many a line as luma when subsampled.
        let (sample, chroma) = if format.full_chroma() {
            (2, (width * 4, height))
        } else {
            (1, (width, height / 2))
        };
        // SAFETY: each plane is written within its own size while the buffer is locked.
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)),
                0
            );
            for (plane, (bytes, lines)) in [(0, (width * sample, height)), (1, chroma)] {
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&buffer, plane);
                let base = CVPixelBufferGetBaseAddressOfPlane(&buffer, plane).cast::<u8>();
                assert!(bytes <= stride && lines <= CVPixelBufferGetHeightOfPlane(&buffer, plane));
                for y in 0..lines {
                    let line = std::slice::from_raw_parts_mut(base.add(y * stride), bytes);
                    let grey = |at: usize| match plane {
                        0 => blocks[y / BLOCK * columns + at / BLOCK],
                        _ => 128,
                    };
                    for (at, value) in line.iter_mut().enumerate() {
                        let high = at % sample == sample - 1;
                        *value = if high { grey(at / sample) } else { 0 };
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        }
        buffer
    }

    /// Encodes `frames` busy pictures at 60 a second, held to `bitrate` bits a second, and
    /// returns what came out.
    fn hold(
        encoder: &Encoder,
        (sink, received): (&FrameSink, &mut deskstream_net::EncodedFrames),
        pictures: &[CFRetained<CVPixelBuffer>],
        range: (i64, i64),
        bitrate: u32,
    ) -> Vec<EncodedFrame> {
        sink.limit_bitrate(bitrate);
        encode_paced(encoder, received, pictures, range, 60)
    }

    /// Encodes `frames` pictures at `fps`, the first as the `from`th at that rate, and returns
    /// what came out.
    fn encode_paced(
        encoder: &Encoder,
        received: &mut deskstream_net::EncodedFrames,
        pictures: &[CFRetained<CVPixelBuffer>],
        (from, frames): (i64, i64),
        fps: u32,
    ) -> Vec<EncodedFrame> {
        let started = std::time::Instant::now();
        for index in 0..frames {
            let image = &pictures[(from + index) as usize % pictures.len()];
            encoder.encode(image, unsafe { CMTime::new(from + index, fps as i32) });
            let due = started + std::time::Duration::from_secs(1) * (index as u32 + 1) / fps;
            std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
        }
        encoder.finish();
        std::iter::from_fn(|| received.try_recv()).collect()
    }

    fn megabits_per_second(frames: &[EncodedFrame], pictures: i64) -> f64 {
        let bytes: usize = frames.iter().map(|frame| frame.data.len()).sum();
        bytes as f64 * 8.0 * 60.0 / pictures as f64 / 1e6
    }

    #[test]
    fn a_new_bitrate_takes_effect_without_a_keyframe() {
        // The last goes to x264.
        for (format, size, fps) in [
            (VideoFormat::HevcMain, (1280, 720), 60),
            (VideoFormat::HevcMain444_10, (640, 360), 60),
            (VideoFormat::H264, (1280, 720), 60),
            (VideoFormat::H264, (3840, 2160), 120),
        ] {
            let bitrate = crate::sizing::bitrate(size, fps, format);
            let config = EncoderConfig {
                format,
                width: size.0,
                height: size.1,
                fps,
                bitrate,
            };
            let (sink, mut received) = FrameSink::new(FRAMES as usize);
            let encoder = Encoder::new(&config, sink.clone()).unwrap();
            let pictures: Vec<_> = (0..8)
                .map(|index| busy(format, (size.0 as usize, size.1 as usize), index, 64))
                .collect();
            let mut rates = Vec::new();
            for (step, limit) in [u32::MAX, bitrate / 2, u32::MAX].into_iter().enumerate() {
                let from = step as i64 * FRAMES;
                let frames = hold(
                    &encoder,
                    (&sink, &mut received),
                    &pictures,
                    (from, FRAMES),
                    limit,
                );
                assert_eq!(frames.len(), FRAMES as usize, "{format:?} step {step}");
                let keyframes = frames.iter().filter(|frame| frame.keyframe).count();
                assert_eq!(keyframes, usize::from(step == 0), "{format:?} step {step}");
                // The first half of each step still settles.
                rates.push(megabits_per_second(
                    &frames[FRAMES as usize / 2..],
                    FRAMES / 2,
                ));
            }
            println!("{format:?} at {size:?}, {fps} fps: {rates:.1?} Mb/s of {bitrate}");
            assert!(
                rates[1] < 0.7 * rates[0] && rates[2] > 1.4 * rates[1],
                "{format:?}: {rates:?}"
            );
        }
    }

    #[test]
    fn a_new_frame_rate_takes_effect_without_a_keyframe() {
        const SECONDS: u32 = 2;
        let size = (1920, 1080);
        for format in [VideoFormat::HevcMain, VideoFormat::H264] {
            let rate = |fps| (fps, crate::sizing::bitrate(size, fps, format));
            let config = EncoderConfig {
                format,
                width: size.0,
                height: size.1,
                fps: 60,
                bitrate: rate(60).1,
            };
            let (sink, mut received) = FrameSink::new(60 * SECONDS as usize);
            let encoder = Encoder::new(&config, sink).unwrap();
            let pictures: Vec<_> = (0..8)
                .map(|index| busy(format, (size.0 as usize, size.1 as usize), index, 64))
                .collect();
            for (step, (fps, bitrate)) in [60, 30, 60].map(rate).into_iter().enumerate() {
                if step > 0 {
                    encoder.change_rate(fps, bitrate).unwrap();
                }
                let count = fps * SECONDS;
                let from = i64::from(count) * step as i64;
                let frames = encode_paced(
                    &encoder,
                    &mut received,
                    &pictures,
                    (from, i64::from(count)),
                    fps,
                );
                assert_eq!(frames.len(), count as usize, "{format:?} step {step}");
                let keyframes = frames.iter().filter(|frame| frame.keyframe).count();
                assert_eq!(keyframes, usize::from(step == 0), "{format:?} step {step}");
                // The first half of each step still settles.
                let settled = &frames[frames.len() / 2..];
                let bytes: usize = settled.iter().map(|frame| frame.data.len()).sum();
                let sent = bytes as f64 * 8.0 * f64::from(fps) / settled.len() as f64;
                println!(
                    "{format:?} at {fps} fps: {:.1} Mb/s of {:.1}",
                    sent / 1e6,
                    f64::from(bitrate) / 1e6
                );
                let part = sent / f64::from(bitrate);
                assert!(
                    (0.8..1.2).contains(&part),
                    "{format:?} at {fps} fps: {part}"
                );
            }
            encoder.change_rate(120, rate(120).1).unwrap_err();

            // Lowered before its first frame, as while paused, it starts at the lower level.
            let (sink, _received) = FrameSink::new(1);
            let encoder = Encoder::new(&config, sink).unwrap();
            encoder.change_rate(30, rate(30).1).unwrap();
            encoder.encode(&pictures[0], unsafe { CMTime::new(0, 30) });
            encoder.finish();
            encoder.change_rate(60, rate(60).1).unwrap_err();
        }
    }

    /// Prints how many frames of a busy 3840x2160 stream at 60 fps the hardware keeps at a part
    /// of its bitrate.
    fn measure_busy_4k(format: VideoFormat) {
        let size = (3840, 2160);
        let bitrate = crate::sizing::bitrate(size, 60, format);
        let config = EncoderConfig {
            format,
            width: size.0,
            height: size.1,
            fps: 60,
            bitrate,
        };
        for amplitude in [48, 128] {
            let (sink, mut received) = FrameSink::new(FRAMES as usize * 3);
            let encoder = Encoder::new(&config, sink.clone()).unwrap();
            let pictures: Vec<_> = (0..8)
                .map(|index| busy(format, (size.0 as usize, size.1 as usize), index, amplitude))
                .collect();
            for (step, part) in [1, 2, 4].into_iter().enumerate() {
                let count = FRAMES * 2;
                let from = step as i64 * count;
                let frames = hold(
                    &encoder,
                    (&sink, &mut received),
                    &pictures,
                    (from, count),
                    bitrate / part,
                );
                println!(
                    "{} noise {amplitude}, 1/{part} of {} Mb/s: {} of {count} frames, {:.0} Mb/s, {} keyframes",
                    format.name(),
                    bitrate / 1_000_000,
                    frames.len(),
                    megabits_per_second(&frames, count),
                    frames.iter().filter(|frame| frame.keyframe).count()
                );
            }
        }
    }

    #[test]
    #[ignore = "measures the hardware encoder; run alone by name on an idle Mac"]
    fn measures_busy_4k_at_parts_of_its_bitrate() {
        measure_busy_4k(VideoFormat::HevcMain);
        measure_busy_4k(VideoFormat::H264);
    }

    #[test]
    #[ignore = "can panic the Mac; run alone by name on a Mac whose work is saved"]
    fn measures_busy_4k_444_10_bit_at_parts_of_its_bitrate() {
        measure_busy_4k(VideoFormat::HevcMain444_10);
    }

    /// The 10-bit 4:4:4 encoder at the sizes sessions use, which a fault in the hardware encoder
    /// can turn into a kernel panic: run only on a Mac whose work is saved, one test at a time.
    #[test]
    #[ignore = "can panic the Mac; run alone by name on a Mac whose work is saved"]
    fn encodes_hevc_444_10_bit_at_1440p() {
        let shape = encode_clip(VideoFormat::HevcMain444_10, (2560, 1440));
        assert_eq!(shape.map(|shape| shape.chroma), Some(3));
    }

    #[test]
    #[ignore = "can panic the Mac; run alone by name on a Mac whose work is saved"]
    fn encodes_hevc_444_10_bit_at_5k() {
        let shape = encode_clip(VideoFormat::HevcMain444_10, (5120, 2880));
        assert_eq!(shape.map(|shape| shape.chroma), Some(3));
    }
}
