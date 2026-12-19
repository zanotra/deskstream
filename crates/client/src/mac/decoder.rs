//! Hardware HEVC and H.264 decoding with VideoToolbox, one access unit at a time and without
//! reordering, into IOSurface-backed pixel buffers Metal can sample directly.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Mutex;

use anyhow::{Context, Result};
use deskstream_proto::control::Codec;
use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_FullRangeVideo,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVYCbCrMatrixGetIntegerCodePointForString, kCVImageBufferYCbCrMatrixKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey,
};
use objc2_metal::MTLPixelFormat;
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTSessionSetProperty, kVTDecompressionPropertyKey_RealTime,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

use super::cf::dictionary;
use crate::annexb::length_prefixed;
use crate::yuv::{Matrix, Samples};

/// How a decoded picture's two planes are laid out, from its pixel format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub name: &'static str,
    pub luma: MTLPixelFormat,
    pub chroma: MTLPixelFormat,
    pub full_range: bool,
    pub bits: u32,
}

impl Layout {
    /// The biplanar formats VideoToolbox decodes to. 10-bit ones keep each sample in the high
    /// bits of 16.
    fn of(pixel_format: u32) -> Option<Self> {
        let eight = (MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm, 8);
        let ten = (MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm, 10);
        let (name, (luma, chroma, bits), full_range) = match &pixel_format.to_be_bytes() {
            b"420v" => ("420v (8-bit 4:2:0)", eight, false),
            b"420f" => ("420f (8-bit 4:2:0)", eight, true),
            b"x420" => ("x420 (10-bit 4:2:0)", ten, false),
            b"xf20" => ("xf20 (10-bit 4:2:0)", ten, true),
            b"444v" => ("444v (8-bit 4:4:4)", eight, false),
            b"444f" => ("444f (8-bit 4:4:4)", eight, true),
            b"x444" => ("x444 (10-bit 4:4:4)", ten, false),
            b"xf44" => ("xf44 (10-bit 4:4:4)", ten, true),
            _ => return None,
        };
        Some(Self {
            name,
            luma,
            chroma,
            full_range,
            bits,
        })
    }
}

/// A decoded picture, which stays the decoder's to reuse once dropped.
pub struct Picture {
    pub buffer: CFRetained<CVPixelBuffer>,
    pub layout: Layout,
    pub samples: Samples,
    pub size: (u32, u32),
}

impl Picture {
    fn new(buffer: CFRetained<CVPixelBuffer>) -> Result<Self> {
        let format = CVPixelBufferGetPixelFormatType(&buffer);
        let layout = Layout::of(format).with_context(|| {
            format!(
                "the decoder gave pictures in {}, which this client cannot show",
                String::from_utf8_lossy(&format.to_be_bytes())
            )
        })?;
        // SAFETY: a framework constant, and a null mode pointer the call allows.
        let matrix = unsafe { buffer.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut()) }
            .and_then(|matrix| matrix.downcast::<CFString>().ok())
            .map(|matrix| CVYCbCrMatrixGetIntegerCodePointForString(Some(&matrix)))
            .map_or(Matrix::Bt709, Matrix::from_code_point);
        let size = (
            CVPixelBufferGetWidth(&buffer) as u32,
            CVPixelBufferGetHeight(&buffer) as u32,
        );
        Ok(Self {
            samples: Samples {
                matrix,
                full_range: layout.full_range,
                bits: layout.bits,
                high_bits_of_16: layout.bits > 8,
            },
            buffer,
            layout,
            size,
        })
    }
}

/// What the output callback hands back for the frame being decoded.
type Outputs = Mutex<Vec<Result<CFRetained<CVPixelBuffer>, i32>>>;

pub struct Decoder {
    pub codec: Codec,
    parameter_sets: Vec<Vec<u8>>,
    format: Option<CFRetained<CMFormatDescription>>,
    session: Option<CFRetained<VTDecompressionSession>>,
    /// The callback's refcon: boxed so its address outlives every session made with it.
    outputs: Box<Outputs>,
}

impl Decoder {
    /// A decoder for `codec`, which makes its session from the parameter sets of the first
    /// keyframe.
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            parameter_sets: Vec::new(),
            format: None,
            session: None,
            outputs: Box::default(),
        }
    }

    /// Decodes one access unit and returns the picture it gave, if any.
    pub fn decode(&mut self, unit: &[u8]) -> Result<Option<Picture>> {
        let prefixed = length_prefixed(unit, self.codec);
        if !prefixed.parameter_sets.is_empty() && prefixed.parameter_sets != self.parameter_sets {
            self.flush();
            let format = format_description(self.codec, &prefixed.parameter_sets)?;
            self.session = Some(session(self.codec, &format, Some(&self.outputs))?);
            self.format = Some(format);
            self.parameter_sets = prefixed
                .parameter_sets
                .iter()
                .map(|set| set.to_vec())
                .collect();
        }
        let (Some(session), Some(format)) = (&self.session, &self.format) else {
            anyhow::bail!("the stream sent pictures before its parameter sets");
        };
        if prefixed.data.is_empty() {
            return Ok(None);
        }
        let sample = sample(format, &prefixed.data)?;
        let mut info = VTDecodeInfoFlags(0);
        // SAFETY: no asynchronous flag, so the callback runs before this returns, while the
        // sample and the outputs are alive.
        let status = unsafe {
            session.decode_frame(&sample, VTDecodeFrameFlags(0), ptr::null_mut(), &mut info)
        };
        anyhow::ensure!(
            status == 0,
            "VideoToolbox could not decode a frame ({status})"
        );
        let outputs = std::mem::take(&mut *self.outputs.lock().unwrap_or_else(|p| p.into_inner()));
        match outputs.into_iter().last() {
            None => Ok(None),
            Some(Ok(buffer)) => Picture::new(buffer).map(Some),
            Some(Err(status)) => anyhow::bail!("VideoToolbox failed a frame ({status})"),
        }
    }

    /// Ends the session, so the next keyframe starts a new one.
    pub fn flush(&mut self) {
        if let Some(session) = self.session.take() {
            // SAFETY: the session is ours and no decode is running.
            unsafe { session.invalidate() };
        }
        self.format = None;
        self.parameter_sets.clear();
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Whether this Mac decodes the stream `parameter_sets` describe in hardware.
pub fn decodes(codec: Codec, parameter_sets: &[&[u8]]) -> bool {
    let made =
        format_description(codec, parameter_sets).and_then(|format| session(codec, &format, None));
    match made {
        Ok(session) => {
            // SAFETY: the session is ours and never decoded.
            unsafe { session.invalidate() };
            true
        }
        Err(error) => {
            tracing::debug!("{error:#}");
            false
        }
    }
}

fn format_description(codec: Codec, sets: &[&[u8]]) -> Result<CFRetained<CMFormatDescription>> {
    let pointers: Vec<NonNull<u8>> = sets.iter().map(|set| NonNull::from(*set).cast()).collect();
    let sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let pointers_at = NonNull::new(pointers.as_ptr().cast_mut()).context("no parameter sets")?;
    let sizes_at = NonNull::new(sizes.as_ptr().cast_mut()).context("no parameter sets")?;
    let mut format: *const CMFormatDescription = ptr::null();
    // SAFETY: the arrays hold `sets.len()` entries and outlive the call, which copies the sets.
    let status = unsafe {
        match codec {
            Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                sets.len(),
                pointers_at,
                sizes_at,
                4,
                NonNull::from(&mut format),
            ),
            Codec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                sets.len(),
                pointers_at,
                sizes_at,
                4,
                None,
                NonNull::from(&mut format),
            ),
        }
    };
    anyhow::ensure!(
        status == 0,
        "the stream's {} parameter sets describe no format VideoToolbox takes ({status})",
        codec.name()
    );
    let format = NonNull::new(format.cast_mut()).context("no format description")?;
    // SAFETY: the create call returned a +1 reference.
    Ok(unsafe { CFRetained::from_raw(format) })
}

/// The uncompressed two-plane pixel format for pictures of `format`. Left to choose, the decoder
/// gives Apple's lossless-compressed layouts, which Metal cannot sample plane by plane.
fn pixel_format(codec: Codec, format: &CMFormatDescription) -> Result<u32> {
    // SAFETY: framework constants; the extensions hold the types the keys name.
    let (full_range, hvcc) = unsafe {
        let full_range = format
            .extension(kCMFormatDescriptionExtension_FullRangeVideo)
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .is_some_and(|value| value.as_bool());
        let hvcc = format
            .extension(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms)
            .and_then(|atoms| atoms.downcast::<CFDictionary>().ok())
            .and_then(|atoms| {
                atoms
                    .cast_unchecked::<CFString, CFType>()
                    .get(&CFString::from_static_str("hvcC"))
            })
            .and_then(|hvcc| hvcc.downcast::<CFData>().ok())
            .map(|hvcc| hvcc.to_vec());
        (full_range, hvcc)
    };
    // The protocol's H.264 is always 8-bit 4:2:0. HEVC's decoder configuration record says its
    // chroma format and luma bit depth at fixed offsets.
    let (chroma, bits) = match (codec, &hvcc) {
        (Codec::H264, _) => (1, 8),
        (Codec::Hevc, Some(hvcc)) if hvcc.len() > 17 => (hvcc[16] & 0x03, 8 + (hvcc[17] & 0x07)),
        (Codec::Hevc, _) => anyhow::bail!("the HEVC stream's format names no chroma or bit depth"),
    };
    let code = match (chroma, bits, full_range) {
        (1, 8, false) => b"420v",
        (1, 8, true) => b"420f",
        (1, 10, false) => b"x420",
        (1, 10, true) => b"xf20",
        (3, 8, false) => b"444v",
        (3, 8, true) => b"444f",
        (3, 10, false) => b"x444",
        (3, 10, true) => b"xf44",
        _ => {
            anyhow::bail!("this client cannot show {bits}-bit pictures with chroma format {chroma}")
        }
    };
    Ok(u32::from_be_bytes(*code))
}

/// A hardware session for `format`, which gives `outputs` its pictures; a probe passes none.
fn session(
    codec: Codec,
    format: &CMFormatDescription,
    outputs: Option<&Outputs>,
) -> Result<CFRetained<VTDecompressionSession>> {
    let yes: &CFType = CFBoolean::new(true);
    let empty = CFDictionary::<CFString, CFType>::empty();
    let pixel_format = CFNumber::new_i64(i64::from(pixel_format(codec, format)?));
    // SAFETY: framework constants.
    let (specification, attributes) = unsafe {
        (
            dictionary(&[(
                kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
                yes,
            )]),
            dictionary(&[
                (kCVPixelBufferPixelFormatTypeKey, &pixel_format),
                (kCVPixelBufferMetalCompatibilityKey, yes),
                (kCVPixelBufferIOSurfacePropertiesKey, &empty),
            ]),
        )
    };
    let callback = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(output_callback),
        decompressionOutputRefCon: outputs.map_or(ptr::null_mut(), |outputs| {
            ptr::from_ref(outputs).cast_mut().cast()
        }),
    };
    let mut session: *mut VTDecompressionSession = ptr::null_mut();
    // SAFETY: the refcon is the decoder's boxed outputs, which outlive the session, or null for
    // a probe that never decodes.
    let status = unsafe {
        VTDecompressionSession::create(
            None,
            format,
            Some(specification.as_opaque()),
            Some(attributes.as_opaque()),
            &callback,
            NonNull::from(&mut session),
        )
    };
    anyhow::ensure!(
        status == 0,
        "VideoToolbox has no hardware decoder for this stream ({status})"
    );
    let session = NonNull::new(session).context("no decompression session")?;
    // SAFETY: the create call returned a +1 reference.
    let session = unsafe { CFRetained::from_raw(session) };
    // SAFETY: a live session and framework constants. Real time is a hint; decoding goes on
    // without it.
    let status =
        unsafe { VTSessionSetProperty(&session, kVTDecompressionPropertyKey_RealTime, Some(yes)) };
    if status != 0 {
        tracing::debug!(status, "the decoder takes no real-time hint");
    }
    Ok(session)
}

/// One access unit, length-prefixed, as a sample of `format`.
fn sample(format: &CMFormatDescription, data: &[u8]) -> Result<CFRetained<CMSampleBuffer>> {
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: a null memory block makes the buffer allocate and own `data.len()` bytes now, which
    // the replace call then fills from `data`.
    unsafe {
        let status = CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            data.len(),
            None,
            ptr::null(),
            0,
            data.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::from(&mut block),
        );
        anyhow::ensure!(status == 0, "could not make a block buffer ({status})");
        let block = CFRetained::from_raw(NonNull::new(block).context("no block buffer")?);
        let status = CMBlockBuffer::replace_data_bytes(
            NonNull::from(data).cast::<c_void>(),
            &block,
            0,
            data.len(),
        );
        anyhow::ensure!(status == 0, "could not fill a block buffer ({status})");
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        let size = data.len();
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            ptr::null(),
            1,
            &size,
            NonNull::from(&mut sample),
        );
        anyhow::ensure!(status == 0, "could not make a sample buffer ({status})");
        Ok(CFRetained::from_raw(
            NonNull::new(sample).context("no sample buffer")?,
        ))
    }
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    _frame_refcon: *mut c_void,
    status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _presentation: CMTime,
    _duration: CMTime,
) {
    // SAFETY: the refcon is the decoder's boxed outputs, alive while its session decodes; a probe
    // passes null and never decodes.
    let Some(outputs) = (unsafe { refcon.cast::<Outputs>().as_ref() }) else {
        return;
    };
    let output = match NonNull::new(image) {
        // SAFETY: the image is valid for the call; retaining it keeps it past the callback.
        Some(image) if status == 0 => Ok(unsafe { CFRetained::retain(image) }),
        // A frame the decoder dropped without an error gives no picture.
        None if status == 0 => return,
        _ => Err(status),
    };
    outputs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(output);
}
