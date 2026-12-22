//! NVENC through FFmpeg, on D3D11 textures: the capture writes each picture into a texture from
//! the encoder's own pool, which NVENC reads where it is, so no picture ever reaches the CPU.

use std::ffi::{CString, c_int};
use std::ptr;

use deskstream_ffmpeg::{
    self as ffmpeg, AV_OPT_SEARCH_CHILDREN, AV_PKT_FLAG_KEY, AVBufferRef, AVCodecContext,
    AVD3D11VADeviceContext, AVD3D11VAFramesContext, AVFrame, AVHWDeviceContext, AVHWDeviceType,
    AVHWFramesContext, AVPacket, AVPictureType, AVPixelFormat, AVRational, Ffmpeg,
};
use deskstream_proto::control::{Codec, VideoFormat};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, ID3D11Device, ID3D11Texture2D,
};
use windows_core::Interface;

use crate::nvenc;

pub struct Config {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second.
    pub bitrate: u32,
}

pub struct Encoder {
    pub codec: Codec,
    ffmpeg: &'static Ffmpeg,
    context: *mut AVCodecContext,
    frames: *mut AVBufferRef,
    packet: *mut AVPacket,
    next_pts: i64,
    /// The bitrate it was opened with, in bits per second.
    pub bitrate: u32,
}

// SAFETY: FFmpeg's contexts belong to whichever one thread uses the encoder at a time; the D3D11
// device behind them is multithread protected.
unsafe impl Send for Encoder {}

/// A picture for the encoder: one texture of its pool, which returns there when dropped.
pub struct InputFrame {
    ffmpeg: &'static Ffmpeg,
    frame: *mut AVFrame,
}

impl InputFrame {
    /// The texture to draw into and its index in it.
    pub fn texture(&self) -> (&ID3D11Texture2D, u32) {
        // SAFETY: FFmpeg's D3D11 frames hold the texture in data[0] and its array index in
        // data[1], and the frame keeps the texture alive while it is borrowed here.
        unsafe {
            let raw = &*(&raw const (*self.frame).data[0]).cast::<*mut std::ffi::c_void>();
            let texture = ID3D11Texture2D::from_raw_borrowed(raw)
                .expect("a D3D11 frame always has a texture");
            (texture, (*self.frame).data[1] as usize as u32)
        }
    }
}

impl Drop for InputFrame {
    fn drop(&mut self) {
        // SAFETY: the frame was allocated by av_frame_alloc and is freed once.
        unsafe { (self.ffmpeg.avutil.av_frame_free)(&mut self.frame) };
    }
}

/// An encoded picture: Annex B, with parameter sets ahead of every keyframe.
pub struct Packet {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

fn failed(what: &str, status: c_int) -> String {
    format!("{what}: {}", ffmpeg::error_text(status))
}

impl Encoder {
    pub fn new(device: &ID3D11Device, config: &Config) -> Result<Self, String> {
        let ffmpeg = ffmpeg::ffmpeg().map_err(|error| format!("{error:#}"))?;
        let (name, options) = nvenc::settings(config.format);
        let width = c_int::try_from(config.width).map_err(|_| "the picture is too wide")?;
        let height = c_int::try_from(config.height).map_err(|_| "the picture is too tall")?;
        let fps = c_int::try_from(config.fps).map_err(|_| "the frame rate is too high")?;
        // SAFETY: FFmpeg calls with the pointers it returned. Each allocation is owned by the
        // encoder from here and freed in its Drop, which also frees what a failure leaves.
        unsafe {
            let name_c = CString::new(name).map_err(|_| "a NUL in an encoder name")?;
            let codec = (ffmpeg.avcodec.avcodec_find_encoder_by_name)(name_c.as_ptr());
            if codec.is_null() {
                return Err(format!("FFmpeg has no {name} encoder"));
            }
            let mut encoder = Self {
                codec: config.format.codec(),
                ffmpeg,
                context: ptr::null_mut(),
                frames: ptr::null_mut(),
                packet: ptr::null_mut(),
                next_pts: 0,
                bitrate: config.bitrate,
            };

            let mut device_ref =
                (ffmpeg.avutil.av_hwdevice_ctx_alloc)(AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
            if device_ref.is_null() {
                return Err("FFmpeg could not make a D3D11 device context".to_owned());
            }
            let hardware = (*device_ref).data.cast::<AVHWDeviceContext>();
            let d3d11 = (*hardware).hwctx.cast::<AVD3D11VADeviceContext>();
            // FFmpeg releases this reference when the device context is freed.
            (*d3d11).device = device.clone().into_raw();
            let status = (ffmpeg.avutil.av_hwdevice_ctx_init)(device_ref);
            if status < 0 {
                (ffmpeg.avutil.av_buffer_unref)(&mut device_ref);
                return Err(failed("FFmpeg could not use the D3D11 device", status));
            }

            // The pool hands out single BGRA textures the capture can draw into.
            encoder.frames = (ffmpeg.avutil.av_hwframe_ctx_alloc)(device_ref);
            (ffmpeg.avutil.av_buffer_unref)(&mut device_ref);
            if encoder.frames.is_null() {
                return Err("FFmpeg could not make a frame pool".to_owned());
            }
            let pool = (*encoder.frames).data.cast::<AVHWFramesContext>();
            (*pool).format = AVPixelFormat::AV_PIX_FMT_D3D11;
            (*pool).sw_format = AVPixelFormat::AV_PIX_FMT_BGRA;
            (*pool).width = width;
            (*pool).height = height;
            (*(*pool).hwctx.cast::<AVD3D11VAFramesContext>()).BindFlags =
                D3D11_BIND_RENDER_TARGET.0 as u32;
            let status = (ffmpeg.avutil.av_hwframe_ctx_init)(encoder.frames);
            if status < 0 {
                return Err(failed("FFmpeg could not make the frame pool", status));
            }

            encoder.context = (ffmpeg.avcodec.avcodec_alloc_context3)(codec);
            if encoder.context.is_null() {
                return Err("FFmpeg could not make an encoder".to_owned());
            }
            let context = encoder.context;
            (*context).width = width;
            (*context).height = height;
            (*context).time_base = AVRational { num: 1, den: fps };
            (*context).framerate = AVRational { num: fps, den: 1 };
            (*context).pix_fmt = AVPixelFormat::AV_PIX_FMT_D3D11;
            (*context).sw_pix_fmt = AVPixelFormat::AV_PIX_FMT_BGRA;
            (*context).hw_frames_ctx = (ffmpeg.avutil.av_buffer_ref)(encoder.frames);
            encoder.set_bitrate(config.bitrate);
            // Keyframes only when the session asks for one.
            (*context).gop_size = c_int::MAX;
            (*context).max_b_frames = 0;
            for (option, value) in options {
                let option_c = CString::new(option).map_err(|_| "a NUL in an option")?;
                let value_c = CString::new(value).map_err(|_| "a NUL in an option")?;
                let status = (ffmpeg.avutil.av_opt_set)(
                    (*context).priv_data,
                    option_c.as_ptr(),
                    value_c.as_ptr(),
                    AV_OPT_SEARCH_CHILDREN as c_int,
                );
                if status < 0 {
                    return Err(failed(&format!("{name} refused {option}={value}"), status));
                }
            }
            let status = (ffmpeg.avcodec.avcodec_open2)(context, codec, ptr::null_mut());
            if status < 0 {
                return Err(failed(
                    &format!("NVENC could not start {}", config.format.name()),
                    status,
                ));
            }
            encoder.packet = (ffmpeg.avcodec.av_packet_alloc)();
            if encoder.packet.is_null() {
                return Err("FFmpeg could not allocate a packet".to_owned());
            }
            Ok(encoder)
        }
    }

    /// Sets the bits per second from the next picture on. FFmpeg compares these fields with what
    /// NVENC runs at before every picture, and changes it in place when they differ: with a
    /// keyframe to go lower, which NVENC would only do halfway otherwise.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        // SAFETY: the context is live, and nothing else uses it during this call.
        let context = unsafe { &mut *self.context };
        context.bit_rate = i64::from(bitrate);
        context.rc_max_rate = i64::from(bitrate);
        // One frame's worth of buffer: a frame never waits behind the ones before it.
        context.rc_buffer_size = bitrate as c_int / context.framerate.num.max(1);
    }

    /// A texture from the pool to draw the next picture into.
    pub fn frame(&self) -> Result<InputFrame, String> {
        // SAFETY: a fresh frame is filled from the live pool; it is freed by InputFrame's Drop.
        unsafe {
            let frame = (self.ffmpeg.avutil.av_frame_alloc)();
            if frame.is_null() {
                return Err("FFmpeg could not allocate a frame".to_owned());
            }
            let input = InputFrame {
                ffmpeg: self.ffmpeg,
                frame,
            };
            let status = (self.ffmpeg.avutil.av_hwframe_get_buffer)(self.frames, frame, 0);
            if status < 0 {
                return Err(failed("the frame pool has no texture", status));
            }
            Ok(input)
        }
    }

    /// Encodes `frame`, as a keyframe when asked, and hands over what NVENC made of it.
    pub fn encode(
        &mut self,
        frame: &InputFrame,
        keyframe: bool,
        out: &mut dyn FnMut(Packet),
    ) -> Result<(), String> {
        // SAFETY: the frame came from this encoder's pool and the context is open. FFmpeg takes
        // its own reference to the frame, so it may be sent again later.
        unsafe {
            (*frame.frame).pict_type = if keyframe {
                AVPictureType::AV_PICTURE_TYPE_I
            } else {
                AVPictureType::AV_PICTURE_TYPE_NONE
            };
            (*frame.frame).pts = self.next_pts;
            self.next_pts += 1;
            let status = (self.ffmpeg.avcodec.avcodec_send_frame)(self.context, frame.frame);
            if status < 0 {
                return Err(failed("NVENC refused a picture", status));
            }
        }
        self.drain(out)
    }

    /// Hands over every packet NVENC has finished.
    fn drain(&mut self, out: &mut dyn FnMut(Packet)) -> Result<(), String> {
        loop {
            // SAFETY: the context and packet are live; the packet's data is copied out before
            // it is unreferenced.
            unsafe {
                let status =
                    (self.ffmpeg.avcodec.avcodec_receive_packet)(self.context, self.packet);
                if status == ffmpeg::AGAIN || status == ffmpeg::END_OF_FILE {
                    return Ok(());
                }
                if status < 0 {
                    return Err(failed("NVENC failed a picture", status));
                }
                let packet = &*self.packet;
                let data = std::slice::from_raw_parts(packet.data, packet.size as usize).to_vec();
                out(Packet {
                    data,
                    keyframe: packet.flags & AV_PKT_FLAG_KEY as c_int != 0,
                });
                (self.ffmpeg.avcodec.av_packet_unref)(self.packet);
            }
        }
    }

    /// Ends the stream and hands over what is still in the encoder.
    pub fn finish(&mut self, out: &mut dyn FnMut(Packet)) -> Result<(), String> {
        // SAFETY: a null frame tells the open encoder to flush.
        let status = unsafe { (self.ffmpeg.avcodec.avcodec_send_frame)(self.context, ptr::null()) };
        if status < 0 && status != ffmpeg::END_OF_FILE {
            return Err(failed("NVENC could not finish", status));
        }
        self.drain(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: each pointer is either null or owned here, and freed once; the free functions
        // accept null.
        unsafe {
            (self.ffmpeg.avcodec.av_packet_free)(&mut self.packet);
            (self.ffmpeg.avcodec.avcodec_free_context)(&mut self.context);
            (self.ffmpeg.avutil.av_buffer_unref)(&mut self.frames);
        }
    }
}
