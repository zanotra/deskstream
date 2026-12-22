use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Mutex;

use bytes::Bytes;
use deskstream_net::FrameSink;
use deskstream_proto::control::Codec;
use objc2_core_media::CMTime;
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
};
use tracing::{info, warn};

use super::{EncoderConfig, PIXEL_FORMAT_420V, encoded_frame};

unsafe extern "C" {
    fn deskstream_x264_open(
        width: c_int,
        height: c_int,
        fps: c_int,
        kbps: c_int,
        threads: c_int,
    ) -> *mut c_void;
    fn deskstream_x264_set_bitrate(encoder: *mut c_void, kbps: c_int) -> c_int;
    fn deskstream_x264_encode(
        encoder: *mut c_void,
        buffer: *const CVImageBuffer,
        pts: i64,
        force_idr: c_int,
        data: *mut *const u8,
        keyframe: *mut c_int,
    ) -> c_int;
    fn x264_encoder_close(encoder: *mut c_void);
}

struct Session {
    handle: NonNull<c_void>,
    pts: i64,
    kbps: i32,
}

// SAFETY: access to the handle and its output is exclusive under the mutex.
// x264 has no calling-thread affinity.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: this session owns the open encoder and no call can outlive it.
        unsafe { x264_encoder_close(self.handle.as_ptr()) };
    }
}

pub struct X264 {
    session: Mutex<Session>,
    size: (usize, usize),
    /// The bitrate it was opened with, in bits per second.
    bitrate: u32,
    frames: FrameSink,
}

fn kbps(bitrate: u32) -> i32 {
    (bitrate / 1000).max(1) as i32
}

impl X264 {
    pub(super) fn new(config: &EncoderConfig, frames: FrameSink) -> Result<Self, String> {
        let (width, height, fps) = (config.width, config.height, config.fps);
        let kbps = kbps(config.bitrate);
        // Limit concurrent slices even on a large host. More workers cost CPU
        // without improving the 120 Hz deadline on an M5 Pro.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32;
        // SAFETY: these are the negotiated dimensions, rate and bounded worker count.
        let handle =
            unsafe { deskstream_x264_open(width as i32, height as i32, fps as i32, kbps, threads) };
        let handle = NonNull::new(handle).ok_or_else(|| {
            format!("x264 could not open {width}x{height} at {fps} fps and {kbps} kbps")
        })?;
        info!(width, height, fps, kbps, threads, "x264 encoder ready");
        Ok(Self {
            session: Mutex::new(Session {
                handle,
                pts: 0,
                kbps,
            }),
            size: (width as usize, height as usize),
            bitrate: config.bitrate,
            frames,
        })
    }

    pub(super) fn encode(&self, image: &CVImageBuffer, presentation: CMTime) {
        let size = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let format = CVPixelBufferGetPixelFormatType(image);
        if size != self.size || format != PIXEL_FORMAT_420V {
            warn!(?size, format, expected = ?self.size, "unexpected x264 input");
            self.frames.lost();
            return;
        }
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kbps = kbps(self.frames.bitrate(self.bitrate));
        if session.kbps != kbps {
            session.kbps = kbps;
            // SAFETY: the encoder is open, and the lock keeps this between two frames.
            let status = unsafe { deskstream_x264_set_bitrate(session.handle.as_ptr(), kbps) };
            if status != 0 {
                warn!(status, kbps, "x264 did not take the new bitrate");
            }
        }
        let mut data = ptr::null();
        let mut keyframe = 0;
        // SAFETY: the retained NV12 buffer matches the encoder dimensions. The
        // shim locks its two planes until x264 has consumed all input.
        let bytes = unsafe {
            deskstream_x264_encode(
                session.handle.as_ptr(),
                image,
                session.pts,
                self.frames.take_keyframe_request().into(),
                &mut data,
                &mut keyframe,
            )
        };
        session.pts += 1;
        if bytes <= 0 || data.is_null() {
            warn!(status = bytes, "x264 did not produce a frame");
            self.frames.lost();
            return;
        }
        // SAFETY: the encoder owns these bytes until the next call, excluded
        // by the lock. The network queue needs an independent copy.
        let packet =
            Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(data, bytes as usize) });
        self.frames.push(encoded_frame(
            Codec::H264,
            packet,
            keyframe != 0,
            presentation,
        ));
    }
}
