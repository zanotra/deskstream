//! Hardware decoding with FFmpeg on D3D11VA, on the shared D3D11 device. Pictures stay where the
//! GPU decoded them: each is a slice of the decoder's texture array, which the renderer reads
//! directly.

use std::ffi::c_int;
use std::ptr;

use anyhow::{Context, Result, bail};
use deskstream_proto::control::{Codec, VideoFormat};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_DECODER_PROFILE_H264_VLD_NOFGT, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
    D3D11_TEX2D_VDOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VDOV_DIMENSION_TEXTURE2D,
    D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, D3D11_VIDEO_DECODER_CONFIG, D3D11_VIDEO_DECODER_DESC,
    D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, ID3D11Device,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_Y410, DXGI_SAMPLE_DESC,
};
use windows_core::{GUID, Interface};

use super::d3d::Device;
use deskstream_ffmpeg::{
    self as ffmpeg, AVCodecContext, AVCodecID, AVFrame, AVPacket, AVPixelFormat, Ffmpeg,
};

/// The DXVA profiles of HEVC's range extensions, which the Windows SDK names only for D3D12
/// (`D3D12_VIDEO_DECODE_PROFILE_HEVC_MAIN_444`, `…_MAIN10_444`) though D3D11 decoders offer them.
const HEVC_MAIN_444: GUID = GUID::from_u128(0x4008018f_f537_4b36_98cf_61af8a2c1a33);
const HEVC_MAIN10_444: GUID = GUID::from_u128(0x0dabeffa_4458_4602_bc03_0795659d617c);

/// The DXVA profile that decodes `format` and the texture format it decodes into.
fn dxva_profile(format: VideoFormat) -> (GUID, DXGI_FORMAT) {
    match format {
        VideoFormat::H264 => (D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12),
        VideoFormat::HevcMain => (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12),
        VideoFormat::HevcMain444 => (HEVC_MAIN_444, DXGI_FORMAT_AYUV),
        VideoFormat::HevcMain444_10 => (HEVC_MAIN10_444, DXGI_FORMAT_Y410),
    }
}

/// The formats this PC decodes on `device` and can draw, in order of preference: full chroma
/// first, then 4:2:0, which needs half the bitrate of H.264.
pub fn decodable_formats(device: &ID3D11Device) -> Result<Vec<VideoFormat>> {
    ffmpeg::ffmpeg()?;
    let video: ID3D11VideoDevice = device
        .cast()
        .context("the D3D11 device cannot decode video")?;
    // SAFETY: COM calls on the live video device with valid arguments.
    unsafe {
        let profiles: Vec<GUID> = (0..video.GetVideoDecoderProfileCount())
            .filter_map(|index| video.GetVideoDecoderProfile(index).ok())
            .collect();
        // The renderer's video processor must take the decoder's texture as input too.
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: 1920,
            InputHeight: 1080,
            OutputWidth: 1920,
            OutputHeight: 1080,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            ..Default::default()
        };
        let processor = video
            .CreateVideoProcessorEnumerator(&desc)
            .context("the GPU has no video processor")?;
        Ok(VideoFormat::ALL
            .into_iter()
            .filter(|&format| {
                let (profile, texture) = dxva_profile(format);
                profiles.contains(&profile)
                    && video
                        .CheckVideoDecoderFormat(&profile, texture)
                        .is_ok_and(|supported| supported.as_bool())
                    && processor
                        .CheckVideoProcessorFormat(texture)
                        .is_ok_and(|flags| {
                            flags & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 != 0
                        })
            })
            .collect())
    }
}

/// The most bytes one frame of a `width` by `height` stream in `format` may take: the bitstream
/// buffer the GPU's driver gives a D3D11 decoder of that size, which FFmpeg fills with the whole
/// frame and cannot enlarge. The RTX 4090's driver gives about 1.5 bytes a pixel, which a 4:4:4
/// keyframe of dense text can outgrow.
pub fn frame_limit(device: &Device, format: VideoFormat, width: u32, height: u32) -> Result<u32> {
    let (profile, texture_format) = dxva_profile(format);
    let video: ID3D11VideoDevice = device.device.cast()?;
    let context: ID3D11VideoContext = device.context.cast()?;
    let desc = D3D11_VIDEO_DECODER_DESC {
        Guid: profile,
        SampleWidth: width,
        SampleHeight: height,
        OutputFormat: texture_format,
    };
    // SAFETY: COM calls on live interfaces with valid descriptions; the buffer is mapped and
    // released between beginning and ending one frame that decodes nothing.
    unsafe {
        let config = (0..video.GetVideoDecoderConfigCount(&desc)?)
            .find_map(|index| {
                let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
                video
                    .GetVideoDecoderConfig(&desc, index, &mut config)
                    .ok()
                    .filter(|()| config.ConfigBitstreamRaw == 1)
                    .map(|()| config)
            })
            .context("the GPU has no decoder for whole frames at this size")?;
        let decoder = video.CreateVideoDecoder(&desc, &config)?;
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        device
            .device
            .CreateTexture2D(&texture_desc, None, Some(&mut texture))?;
        let texture = texture.context("D3D11 returned no texture")?;
        let view_desc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
            DecodeProfile: profile,
            ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VDOV { ArraySlice: 0 },
            },
        };
        let mut view = None;
        video.CreateVideoDecoderOutputView(&texture, &view_desc, Some(&mut view))?;
        let view = view.context("D3D11 returned no decoder view")?;
        context.DecoderBeginFrame(&decoder, &view, 0, None)?;
        let mut size = 0u32;
        let mut data = ptr::null_mut();
        let mapped = context.GetDecoderBuffer(
            &decoder,
            D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
            &mut size,
            &mut data,
        );
        let released = match mapped {
            Ok(()) => context.ReleaseDecoderBuffer(&decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM),
            Err(_) => Ok(()),
        };
        // Ends a frame given no work; the decoder is dropped right after.
        let _ = context.DecoderEndFrame(&decoder);
        mapped?;
        released?;
        Ok(size)
    }
}

/// How a decoded picture is laid out and what colours it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    /// The visible picture inside the decoder's padded texture.
    pub visible: RECT,
    pub full_range: bool,
    pub bt601: bool,
}

/// One decoded picture: a slice of the decoder's texture array. Holding the frame keeps the
/// decoder from reusing the slice.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub index: u32,
    pub format: OutputFormat,
    _frame: Frame,
}

/// An `AVFrame` this side owns.
struct Frame {
    ffmpeg: &'static Ffmpeg,
    frame: *mut AVFrame,
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: the frame was allocated by av_frame_alloc and is freed once.
        unsafe { (self.ffmpeg.avutil.av_frame_free)(&mut self.frame) };
    }
}

pub struct Decoder {
    pub codec: Codec,
    ffmpeg: &'static Ffmpeg,
    context: *mut AVCodecContext,
    packet: *mut AVPacket,
    spare: Option<Frame>,
}

// SAFETY: the decoder is only ever used from one thread at a time; FFmpeg's context has no
// thread affinity.
unsafe impl Send for Decoder {}

/// Picks D3D11 textures, the one output that never leaves the GPU. Without it FFmpeg would fall
/// back to decoding on the CPU, which is far too slow for a stream, so that fails instead.
unsafe extern "C" fn hardware_only(
    _context: *mut AVCodecContext,
    offered: *const AVPixelFormat,
) -> AVPixelFormat {
    let mut at = offered;
    // SAFETY: FFmpeg ends the list with AV_PIX_FMT_NONE.
    unsafe {
        while *at != AVPixelFormat::AV_PIX_FMT_NONE {
            if *at == AVPixelFormat::AV_PIX_FMT_D3D11 {
                return *at;
            }
            at = at.add(1);
        }
    }
    tracing::warn!("FFmpeg offers no D3D11 decoding for this stream");
    AVPixelFormat::AV_PIX_FMT_NONE
}

impl Decoder {
    pub fn new(device: &ID3D11Device, codec: Codec) -> Result<Self> {
        let ffmpeg = ffmpeg::ffmpeg()?;
        let id = match codec {
            Codec::Hevc => AVCodecID::AV_CODEC_ID_HEVC,
            Codec::H264 => AVCodecID::AV_CODEC_ID_H264,
        };
        // SAFETY: FFmpeg calls with the pointers it returned; every allocation is owned by the
        // decoder from here and freed in its Drop, or freed here on failure.
        unsafe {
            let decoder = (ffmpeg.avcodec.avcodec_find_decoder)(id);
            if decoder.is_null() {
                bail!("FFmpeg has no {} decoder", codec.name());
            }
            let mut hardware = (ffmpeg.avutil.av_hwdevice_ctx_alloc)(
                ffmpeg::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            );
            if hardware.is_null() {
                bail!("FFmpeg could not make a D3D11VA device");
            }
            let context = (*hardware).data.cast::<ffmpeg::AVHWDeviceContext>();
            let d3d11 = (*context).hwctx.cast::<ffmpeg::AVD3D11VADeviceContext>();
            // FFmpeg releases the reference when the device context is freed. It fills in the
            // video interfaces and a lock around the immediate context itself.
            (*d3d11).device = device.clone().into_raw();
            let status = (ffmpeg.avutil.av_hwdevice_ctx_init)(hardware);
            if status < 0 {
                (ffmpeg.avutil.av_buffer_unref)(&mut hardware);
                bail!(
                    "FFmpeg could not use the D3D11 device: {}",
                    ffmpeg::error_text(status)
                );
            }
            let mut decoder_context = (ffmpeg.avcodec.avcodec_alloc_context3)(decoder);
            if decoder_context.is_null() {
                (ffmpeg.avutil.av_buffer_unref)(&mut hardware);
                bail!("FFmpeg could not make a decoder");
            }
            // The decoder context takes this reference over and releases it when freed.
            (*decoder_context).hw_device_ctx = hardware;
            (*decoder_context).get_format = Some(hardware_only);
            // Every frame out as soon as it is in: the host sends no reordered frames, and a
            // decoding thread per frame would hold frames back.
            (*decoder_context).flags |= ffmpeg::AV_CODEC_FLAG_LOW_DELAY as c_int;
            (*decoder_context).thread_count = 1;
            // The renderer holds the picture on screen while the next one decodes.
            (*decoder_context).extra_hw_frames = 2;
            let status = (ffmpeg.avcodec.avcodec_open2)(decoder_context, decoder, ptr::null_mut());
            if status < 0 {
                (ffmpeg.avcodec.avcodec_free_context)(&mut decoder_context);
                bail!(
                    "FFmpeg could not open its {} decoder: {}",
                    codec.name(),
                    ffmpeg::error_text(status)
                );
            }
            let packet = (ffmpeg.avcodec.av_packet_alloc)();
            if packet.is_null() {
                (ffmpeg.avcodec.avcodec_free_context)(&mut decoder_context);
                bail!("FFmpeg could not allocate a packet");
            }
            Ok(Self {
                codec,
                ffmpeg,
                context: decoder_context,
                packet,
                spare: None,
            })
        }
    }

    /// Discards everything queued in the decoder, before restarting at a keyframe.
    pub fn flush(&mut self) {
        // SAFETY: the context is live.
        unsafe { (self.ffmpeg.avcodec.avcodec_flush_buffers)(self.context) };
    }

    /// Decodes one access unit and hands every picture it produced to `picture`. A picture comes
    /// out for every frame that goes in.
    pub fn decode(
        &mut self,
        data: &[u8],
        keyframe: bool,
        picture: &mut dyn FnMut(Picture),
    ) -> Result<()> {
        let ffmpeg = self.ffmpeg;
        // SAFETY: the packet borrows `data` only for the send, which copies it since the packet
        // owns no buffer; the context and packet are live.
        unsafe {
            (*self.packet).data = data.as_ptr().cast_mut();
            (*self.packet).size = c_int::try_from(data.len()).context("frame larger than 2 GiB")?;
            (*self.packet).flags = if keyframe {
                ffmpeg::AV_PKT_FLAG_KEY as c_int
            } else {
                0
            };
            let mut status = (ffmpeg.avcodec.avcodec_send_packet)(self.context, self.packet);
            if status == ffmpeg::AGAIN {
                self.receive(picture)?;
                status = (ffmpeg.avcodec.avcodec_send_packet)(self.context, self.packet);
            }
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            if status < 0 {
                bail!(
                    "the decoder refused a frame: {}",
                    ffmpeg::error_text(status)
                );
            }
        }
        self.receive(picture)
    }

    fn receive(&mut self, picture: &mut dyn FnMut(Picture)) -> Result<()> {
        let ffmpeg = self.ffmpeg;
        loop {
            // SAFETY: the context is live; each frame is owned by a `Frame` from allocation.
            let frame = self.spare.take().unwrap_or_else(|| Frame {
                ffmpeg,
                frame: unsafe { (ffmpeg.avutil.av_frame_alloc)() },
            });
            if frame.frame.is_null() {
                bail!("FFmpeg could not allocate a frame");
            }
            let status =
                unsafe { (ffmpeg.avcodec.avcodec_receive_frame)(self.context, frame.frame) };
            match status {
                0 => picture(picture_from(frame)?),
                ffmpeg::AGAIN | ffmpeg::END_OF_FILE => {
                    // receive_frame unrefs the destination before attempting a decode.
                    self.spare = Some(frame);
                    return Ok(());
                }
                status => bail!(
                    "the decoder failed on a frame: {}",
                    ffmpeg::error_text(status)
                ),
            }
        }
    }
}

fn picture_from(frame: Frame) -> Result<Picture> {
    // SAFETY: a D3D11 frame holds its texture array in data[0] and the slice in data[1]; the
    // texture is borrowed from the frame and AddRef'd by the clone.
    unsafe {
        let raw = &*frame.frame;
        if raw.format != AVPixelFormat::AV_PIX_FMT_D3D11.0 {
            bail!("the decoder produced a picture outside the GPU");
        }
        let texture = ID3D11Texture2D::from_raw_borrowed(&raw.data[0].cast())
            .context("the decoder produced no texture")?
            .clone();
        let index = u32::try_from(raw.data[1] as usize).context("bad texture slice")?;
        // FFmpeg takes right and bottom cropping off a hardware frame's size but leaves left and
        // top as offsets.
        let format = OutputFormat {
            visible: RECT {
                left: i32::try_from(raw.crop_left).unwrap_or(0),
                top: i32::try_from(raw.crop_top).unwrap_or(0),
                right: raw.width,
                bottom: raw.height,
            },
            full_range: raw.color_range == ffmpeg::AVColorRange::AVCOL_RANGE_JPEG,
            bt601: matches!(
                raw.colorspace,
                ffmpeg::AVColorSpace::AVCOL_SPC_BT470BG | ffmpeg::AVColorSpace::AVCOL_SPC_SMPTE170M
            ),
        };
        Ok(Picture {
            texture,
            index,
            format,
            _frame: frame,
        })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: both were allocated by FFmpeg in `new` and are freed once.
        unsafe {
            (self.ffmpeg.avcodec.av_packet_free)(&mut self.packet);
            (self.ffmpeg.avcodec.avcodec_free_context)(&mut self.context);
        }
    }
}
