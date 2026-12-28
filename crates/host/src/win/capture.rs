//! Desktop Duplication of the shared monitor, on a thread of its own that draws each new picture
//! into the encoder's texture, encodes it and hands the frames to the session. Windows hands over
//! a picture only when the screen changed, at most as often as it refreshes, so the thread keeps
//! the newest one until the stream's frame interval allows sending it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use deskstream_net::host::View;
use deskstream_net::{CursorSink, EncodedFrame, FrameSink};
use deskstream_proto::control::CursorImage;
use tracing::{debug, info, warn};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_core::Interface;

use super::desktop::{DesktopSwitch, ThreadDesktop};
use super::display::Device;
use super::encoder::{Encoder, InputFrame, Packet};
use super::scale::{Captured, Scaler};
use crate::pacing::{self, Pacer};
use crate::pointer_shape::{self, Kind, Shape};
use crate::stream::Settings;

/// How long a lost duplication, as while a UAC prompt or the lock screen shows, is retried
/// between attempts.
const RETRY: Duration = Duration::from_millis(250);

/// How often a capture that left its device to someone else looks whether it may go on.
const YIELD: Duration = Duration::from_millis(1);

/// What every capture of one session shares.
#[derive(Clone)]
pub struct Source {
    pub device: Arc<Device>,
    pub output: IDXGIOutput5,
    /// The display's size in pixels and refresh rate, to size the stream again.
    pub pixels: (u32, u32),
    pub refresh_hz: f64,
    /// What the client asked the stream to be.
    pub view: View,
    pub settings: Settings,
    /// Stream pixels per desktop pixel, for the pointer's size.
    pub scale: f64,
    pub sink: FrameSink,
    pub cursor: CursorSink,
    /// Bumped whenever capture switches to a new Windows input desktop so input follows at once.
    pub desktop_epoch: Arc<AtomicU64>,
}

// SAFETY: the output is only used to start duplications, which DXGI allows from any thread.
unsafe impl Send for Source {}
unsafe impl Sync for Source {}

/// What the capture thread is asked to do, read between pictures.
#[derive(Default)]
struct Asked {
    stop: AtomicBool,
    paused: AtomicBool,
}

pub struct Capture {
    asked: Arc<Asked>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Starts duplicating into `encoder` on the capture thread, first aligning that thread with
    /// Windows' active input desktop so sessions can begin even on the lock or sign-in screen.
    /// Fails when Windows will not duplicate the display, as in a session with no desktop, even
    /// for one that starts `paused`.
    pub fn start(source: Arc<Source>, encoder: Encoder, paused: bool) -> Result<Self, String> {
        let began = Instant::now();
        let asked = Arc::new(Asked {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(paused),
        });
        let following = Arc::clone(&asked);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let thread = std::thread::Builder::new()
            .name("deskstream-capture".into())
            .spawn(move || {
                let mut desktop = ThreadDesktop::current();
                sync_capture_desktop(&mut desktop, &source.desktop_epoch);
                let duplication = match duplicate(&source) {
                    Ok(duplication) => {
                        info!(took = ?began.elapsed(), "capture started");
                        let _ = ready_tx.send(Ok(()));
                        duplication
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                run(&source, duplication, encoder, &following, &mut desktop);
            })
            .map_err(|error| format!("could not start the capture thread: {error}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                asked,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err("the capture thread ended before starting".to_owned())
            }
        }
    }

    /// Lets the display go and waits, keeping the encoder, or duplicates it again at once.
    pub fn set_paused(&self, paused: bool) {
        self.asked.paused.store(paused, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for Capture {
    /// Stops the capture and waits until the encoder's last frames have reached the sink.
    fn drop(&mut self) {
        let asked = Instant::now();
        self.asked.stop.store(true, Ordering::Release);
        self.wake();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("the capture thread panicked");
        }
        info!(took = ?asked.elapsed(), "capture stopped");
    }
}

fn sync_capture_desktop(desktop: &mut ThreadDesktop, desktop_epoch: &AtomicU64) {
    match desktop.sync_to_input() {
        Ok(DesktopSwitch::Unchanged) => {}
        Ok(DesktopSwitch::Switched { from, to }) => {
            info!(?from, ?to, "capture attached to active input desktop");
            desktop_epoch.fetch_add(1, Ordering::Release);
        }
        Err(error) => debug!("{error}"),
    }
}

fn duplicate(source: &Source) -> Result<IDXGIOutputDuplication, String> {
    // SAFETY: plain DXGI call with a live device and output.
    unsafe {
        source
            .output
            .DuplicateOutput1(&source.device.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])
    }
    .map_err(|error| format!("Windows would not share the display: {error}"))
}

/// A captured desktop frame waiting for the pacer to let it go.
struct Picture {
    captured: Captured,
    /// When Windows presented it, in performance counter ticks.
    presented: i64,
}

fn now_ticks() -> i64 {
    let mut ticks = 0;
    // SAFETY: plain query into a local; it cannot fail on Windows XP or later.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    ticks
}

fn run(
    source: &Source,
    duplication: IDXGIOutputDuplication,
    mut encoder: Encoder,
    asked: &Asked,
    desktop: &mut ThreadDesktop,
) {
    super::raise_thread_priority();
    // The displays stay on and the PC awake for as long as this thread captures.
    // SAFETY: plain call; the state lasts until this thread ends.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    let mut frequency = 0;
    // SAFETY: as for the counter.
    let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
    let mut pacer = Pacer::new(source.settings.fps);
    let mut scaler = Scaler::new(source.settings.width, source.settings.height);
    let mut duplication = Some(duplication);
    let mut pointer = Pointer::default();
    let mut pending: Option<Picture> = None;
    let mut last: Option<InputFrame> = None;
    let mut keyframe = false;
    let codec = encoder.codec;
    let send = |packet: Packet, presented: i64| {
        let encode_us = (now_ticks() - presented) * 1_000_000 / frequency.max(1);
        source.sink.push(EncodedFrame {
            codec,
            data: Bytes::from(packet.data),
            keyframe: packet.keyframe,
            encode_us: encode_us.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            encoded_at: Instant::now(),
        });
    };

    while !asked.stop.load(Ordering::Acquire) && !source.sink.is_closed() {
        if asked.paused.load(Ordering::Acquire) {
            // The first picture of a new duplication is the whole desktop as it is then, so
            // none from before the pause may stand in for it.
            duplication = None;
            pending = None;
            last = None;
            while asked.paused.load(Ordering::Acquire) && !asked.stop.load(Ordering::Acquire) {
                std::thread::park();
            }
            if asked.stop.load(Ordering::Acquire) {
                break;
            }
            sync_capture_desktop(desktop, &source.desktop_epoch);
            match duplicate(source) {
                Ok(again) => duplication = Some(again),
                // Tried again below, as when Windows stops sharing the display.
                Err(error) => debug!("{error}"),
            }
        }
        let Some(current) = &duplication else {
            std::thread::sleep(RETRY);
            sync_capture_desktop(desktop, &source.desktop_epoch);
            match duplicate(source) {
                Ok(again) => {
                    info!("sharing the display again");
                    duplication = Some(again);
                    // The picture may have changed completely meanwhile.
                    source.sink.request_keyframe();
                }
                Err(error) if super::display::find(Some(source.settings.display)).is_err() => {
                    warn!("the display is gone: {error}");
                    source.sink.display_gone(source.settings.display);
                    break;
                }
                Err(error) => debug!("{error}"),
            }
            continue;
        };
        // Not even a wait of zero, which would take the device's lock as well.
        if source.device.reserved() {
            std::thread::sleep(YIELD);
            continue;
        }
        // Poll keyframe requests before waiting so a still desktop answers immediately instead of
        // blocking in AcquireNextFrame first.
        keyframe |= source.sink.take_keyframe_request();
        let due = pacer.wait(Instant::now());
        let wait_ms = pacing::capture_wait_ms(due, pending.is_some(), keyframe && last.is_some());
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: plain DXGI call; a frame acquired is released below before the next.
        let acquired = unsafe { current.AcquireNextFrame(wait_ms, &mut info, &mut resource) };
        match acquired {
            Ok(()) => {
                if info.LastMouseUpdateTime != 0 {
                    pointer.update(current, &info, source);
                }
                if info.LastPresentTime != 0
                    && let Some(resource) = &resource
                {
                    let captured = resource
                        .cast::<ID3D11Texture2D>()
                        .map_err(|error| format!("the desktop is not a texture: {error}"))
                        .and_then(|texture| {
                            let reuse = match pending.take().map(|picture| picture.captured) {
                                Some(Captured::Ready(frame)) => Some(frame),
                                Some(Captured::NeedsScale) | None => None,
                            };
                            scaler.capture(&source.device, &texture, reuse, || encoder.frame())
                        });
                    match captured {
                        Ok(captured) => {
                            pending = Some(Picture {
                                captured,
                                presented: info.LastPresentTime,
                            });
                        }
                        Err(error) => {
                            warn!("{error}");
                            source.sink.lost();
                        }
                    }
                }
                drop(resource);
                // SAFETY: releases the frame acquired above, after the copy was queued.
                if let Err(error) = unsafe { current.ReleaseFrame() } {
                    tracing::debug!("could not release a duplicated frame: {error}");
                }
            }
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
            Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => {
                // A mode change, a full-screen app, or the secure desktop of a UAC prompt or the
                // lock screen. Follow the active input desktop and try re-acquiring immediately so
                // UAC and lock-screen transitions recover without a 250 ms stall.
                info!("Windows stopped sharing the display for now: {error}");
                duplication = None;
                sync_capture_desktop(desktop, &source.desktop_epoch);
                if let Ok(again) = duplicate(source) {
                    info!("sharing the display again");
                    duplication = Some(again);
                    source.sink.request_keyframe();
                }
                continue;
            }
            Err(error) => {
                warn!("the display capture failed: {error}");
                source.sink.capture_stopped();
                break;
            }
        }

        keyframe |= source.sink.take_keyframe_request();
        if !pacer.wait(Instant::now()).is_zero() {
            continue;
        }
        // The newest picture, or the last one again when only a keyframe is wanted, since a
        // still screen gives nothing new to start from.
        let (frame, presented) = match pending.take() {
            Some(Picture {
                captured: Captured::Ready(frame),
                presented,
            }) => (frame, presented),
            Some(Picture {
                captured: Captured::NeedsScale,
                presented,
            }) => {
                let scaled = encoder.frame().and_then(|frame| {
                    scaler.finish(&frame)?;
                    Ok(frame)
                });
                match scaled {
                    Ok(frame) => (frame, presented),
                    Err(error) => {
                        warn!("{error}");
                        source.sink.lost();
                        continue;
                    }
                }
            }
            None if keyframe => match last.take() {
                Some(frame) => (frame, now_ticks()),
                None => continue,
            },
            None => continue,
        };
        let force = std::mem::take(&mut keyframe);
        // From the start of encoding, so the frame rate holds however long encoding takes.
        pacer.sent(Instant::now());
        encoder.set_bitrate(source.sink.bitrate(encoder.bitrate));
        if let Err(error) = encoder.encode(&frame, force, &mut |packet| send(packet, presented)) {
            warn!("{error}");
            source.sink.lost();
        }
        last = Some(frame);
    }
    drop(last);
    if let Err(error) = encoder.finish(&mut |packet| send(packet, now_ticks())) {
        warn!("{error}");
    }
}

/// The pointer's last shape and whether it shows.
#[derive(Default)]
struct Pointer {
    shape: Option<CursorImage>,
    visible: Option<bool>,
    buffer: Vec<u8>,
}

impl Pointer {
    fn update(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        source: &Source,
    ) {
        let mut changed = false;
        if info.PointerShapeBufferSize > 0 {
            self.buffer.resize(info.PointerShapeBufferSize as usize, 0);
            let mut needed = 0;
            let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            // SAFETY: the buffer holds the size Windows asked for.
            let read = unsafe {
                duplication.GetFramePointerShape(
                    self.buffer.len() as u32,
                    self.buffer.as_mut_ptr().cast(),
                    &mut needed,
                    &mut shape,
                )
            };
            match read {
                Ok(()) => {
                    self.shape = Kind::from_dxgi(shape.Type)
                        .and_then(|kind| {
                            pointer_shape::to_image(&Shape {
                                kind,
                                width: shape.Width,
                                height: shape.Height,
                                pitch: shape.Pitch,
                                hot: (shape.HotSpot.x as u32, shape.HotSpot.y as u32),
                                data: &self.buffer,
                            })
                        })
                        .map(|image| {
                            if (source.scale - 1.0).abs() < 1e-3 {
                                image
                            } else {
                                image.scaled(source.scale)
                            }
                        });
                    changed = true;
                }
                Err(error) => tracing::debug!("could not read the pointer's shape: {error}"),
            }
        }
        let visible = info.PointerPosition.Visible.as_bool();
        if self.visible != Some(visible) {
            self.visible = Some(visible);
            changed = true;
        }
        if changed {
            source.cursor.update(self.shape.clone().filter(|_| visible));
        }
    }
}
