//! Hardware decoding through a Media Foundation transform on the shared D3D11 device.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use macstream_proto::control::Codec;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_0_255, MFSampleExtension_CleanPoint,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT601,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{GUID, Interface};

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::H264 => MFVideoFormat_H264,
    }
}

/// The synchronous decoders Media Foundation offers for `codec`, best first. Synchronous only:
/// the hardware path of these decoders runs through D3D11, and the sync interface lets one thread
/// feed a frame and take the picture straight back.
pub fn find_decoders(codec: Codec) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx fills `array` with `count` activation objects that we take ownership of,
    // then the array itself is freed with CoTaskMemFree.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut array,
            &mut count,
        )
        .with_context(|| format!("could not list {} decoders", codec.name()))?;
        if array.is_null() {
            return Ok(Vec::new());
        }
        let found = (0..count as usize)
            .filter_map(|index| (*array.add(index)).take())
            .collect();
        CoTaskMemFree(Some(array as *const _));
        Ok(found)
    }
}

/// The codecs this machine can decode, HEVC first since it needs half the bitrate.
pub fn available_codecs() -> Vec<Codec> {
    [Codec::Hevc, Codec::H264]
        .into_iter()
        .filter(|codec| find_decoders(*codec).is_ok_and(|found| !found.is_empty()))
        .collect()
}

pub fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let mut length = 0u32;
    // SAFETY: the buffer outlives the call and GetString writes at most its length.
    match unsafe {
        activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, Some(&mut length))
    } {
        Ok(()) => String::from_utf16_lossy(&buffer[..length as usize]),
        Err(_) => "unnamed decoder".to_owned(),
    }
}

/// How the decoder's pictures are laid out and what colors they hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    /// The visible picture inside the decoder's possibly padded texture.
    pub visible: RECT,
    pub full_range: bool,
    pub bt601: bool,
}

/// One decoded picture: a slice of the decoder's texture array. Holding the sample keeps the
/// decoder from reusing the slice.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub index: u32,
    pub format: OutputFormat,
    _sample: IMFSample,
}

pub struct Decoder {
    transform: IMFTransform,
    pub codec: Codec,
    pub name: String,
    format: Option<OutputFormat>,
    _manager: IMFDXGIDeviceManager,
}

impl Decoder {
    /// `size` is the stream's expected picture size: the HEVC Store decoder offers no output
    /// until its input type has one. A different size in the bitstream is a stream change.
    pub fn new(device: &ID3D11Device, codec: Codec, size: (u32, u32)) -> Result<Self> {
        let activate = find_decoders(codec)?
            .into_iter()
            .next()
            .with_context(|| format!("this PC has no {} decoder", codec.name()))?;
        let name = friendly_name(&activate);
        // SAFETY: every call below is a COM call on live interfaces with valid arguments.
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .with_context(|| format!("could not start the decoder {name}"))?;
            let attributes = transform
                .GetAttributes()
                .context("decoder has no attributes")?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                bail!("the decoder {name} cannot decode on D3D11");
            }
            attributes
                .SetUINT32(&MF_LOW_LATENCY, 1)
                .context("could not ask for low latency")?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .context("could not create a DXGI device manager")?;
            let manager = manager.context("no DXGI device manager")?;
            manager
                .ResetDevice(device, token)
                .context("could not give the device to Media Foundation")?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .with_context(|| format!("the decoder {name} refused the D3D11 device"))?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            input.SetUINT64(
                &MF_MT_FRAME_SIZE,
                (u64::from(size.0) << 32) | u64::from(size.1),
            )?;
            transform
                .SetInputType(0, &input, 0)
                .with_context(|| format!("the decoder {name} refused {}", codec.name()))?;

            let mut decoder = Self {
                transform,
                codec,
                name,
                format: None,
                _manager: manager,
            };
            // Some decoders only offer an output type once they have seen the parameter sets;
            // those report a stream change on the first frame instead.
            if let Err(error) = decoder.choose_output() {
                tracing::debug!("decoder: no output type yet: {error:#}");
            }
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        // SAFETY: COM calls on the live transform.
        unsafe {
            for index in 0.. {
                let available = self
                    .transform
                    .GetOutputAvailableType(0, index)
                    .context("the decoder offers no NV12 output")?;
                if available.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.transform.SetOutputType(0, &available, 0)?;
                    // Asked only now: the HEVC Store decoder crashes when asked before it has an
                    // output type.
                    let info = self.transform.GetOutputStreamInfo(0)?;
                    let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
                    if info.dwFlags & provides == 0 {
                        bail!(
                            "the decoder {} does not allocate its own pictures",
                            self.name
                        );
                    }
                    self.format = Some(read_format(&available)?);
                    return Ok(());
                }
            }
        }
        unreachable!("the loop only ends by returning")
    }

    /// Discards everything queued in the decoder, before restarting at a keyframe.
    pub fn flush(&mut self) {
        // SAFETY: COM call on the live transform. A failed flush leaves frames that the next
        // keyframe supersedes anyway.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
    }

    /// Decodes one access unit and hands every picture it produced to `picture`. With low
    /// latency on, a picture comes out for every frame that goes in.
    pub fn decode(
        &mut self,
        data: &[u8],
        time_us: u64,
        keyframe: bool,
        picture: &mut dyn FnMut(Picture),
    ) -> Result<()> {
        let sample = make_sample(data, time_us, keyframe)?;
        // SAFETY: COM call with a live sample.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                self.drain(picture)?;
                // SAFETY: as above.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("decoder refused a frame")?;
            }
            Err(error) => return Err(error).context("decoder refused a frame"),
        }
        self.drain(picture)
    }

    fn drain(&mut self, picture: &mut dyn FnMut(Picture)) -> Result<()> {
        loop {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: the buffer array is valid; whatever the decoder put in it is taken back
            // out below so each reference is released exactly once.
            let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        picture(self.picture(sample)?);
                    }
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.choose_output()?
                }
                Err(error) => return Err(error).context("decoder failed on a frame"),
            }
        }
    }

    fn picture(&mut self, sample: IMFSample) -> Result<Picture> {
        let format = match self.format {
            Some(format) => format,
            None => {
                self.choose_output()?;
                self.format
                    .context("decoder produced a picture before its format")?
            }
        };
        // SAFETY: COM calls on the live sample; GetResource writes one interface pointer of the
        // requested type, which `from_raw` takes ownership of.
        unsafe {
            let buffer: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)?
                .cast()
                .context("decoder output is not on the GPU")?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let index = buffer.GetSubresourceIndex()?;
            Ok(Picture {
                texture,
                index,
                format,
                _sample: sample,
            })
        }
    }
}

fn make_sample(data: &[u8], time_us: u64, keyframe: bool) -> Result<IMFSample> {
    let length = u32::try_from(data.len()).context("frame larger than 4 GiB")?;
    // SAFETY: Lock returns a writable pointer to at least `length` bytes until Unlock.
    unsafe {
        let buffer = MFCreateMemoryBuffer(length)?;
        let mut bytes = std::ptr::null_mut();
        buffer.Lock(&mut bytes, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), bytes, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        // Media Foundation counts time in 100 ns units.
        sample.SetSampleTime(time_us.saturating_mul(10) as i64)?;
        if keyframe {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        Ok(sample)
    }
}

fn read_format(media_type: &IMFMediaType) -> Result<OutputFormat> {
    // SAFETY: COM calls on a live media type; the blob is read into a struct of its exact size.
    unsafe {
        let size = media_type
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .context("decoder output has no size")?;
        let (width, height) = ((size >> 32) as i32, size as u32 as i32);
        let mut visible = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let mut area = MFVideoArea::default();
        let bytes = std::slice::from_raw_parts_mut(
            (&mut area as *mut MFVideoArea).cast::<u8>(),
            std::mem::size_of::<MFVideoArea>(),
        );
        if media_type
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
            .is_ok()
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            let (left, top) = (i32::from(area.OffsetX.value), i32::from(area.OffsetY.value));
            visible = RECT {
                left,
                top,
                right: left + area.Area.cx,
                bottom: top + area.Area.cy,
            };
        }
        let full_range = media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok()
            == Some(MFNominalRange_0_255.0 as u32);
        let bt601 = media_type.GetUINT32(&MF_MT_YUV_MATRIX).ok()
            == Some(MFVideoTransferMatrix_BT601.0 as u32);
        Ok(OutputFormat {
            visible,
            full_range,
            bt601,
        })
    }
}
