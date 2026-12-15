//! The decode and present thread: takes frames from the session as they arrive, decodes each on
//! the GPU and presents it at once, so the only queue is the session's own few frames.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use macstream_net::VideoFrame;
use macstream_net::client::InputSender;
use macstream_proto::control::StreamInfo;
use tokio::sync::{Notify, mpsc};
use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGIFactory5,
    IDXGISwapChain1,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::{BOOL, Interface};

use super::convert::{Converter, texture_size};
use super::d3d::Device;
use super::decoder::{Decoder, Picture};
use crate::geometry::letterbox;

#[derive(Default)]
struct Sizes {
    window: (u32, u32),
    video: (u32, u32),
    quit: bool,
}

/// What the window thread and the render thread share: the window's size, the video's size for
/// mapping the pointer, and a wake-up for anything but a new frame.
pub struct Shared {
    sizes: Mutex<Sizes>,
    pub wake: Notify,
}

impl Shared {
    pub fn new(video: (u32, u32)) -> Self {
        Self {
            sizes: Mutex::new(Sizes {
                video,
                ..Sizes::default()
            }),
            wake: Notify::new(),
        }
    }

    fn sizes(&self) -> std::sync::MutexGuard<'_, Sizes> {
        // Plain sizes stay usable after a panic elsewhere.
        self.sizes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_window_size(&self, size: (u32, u32)) {
        self.sizes().window = size;
        self.wake.notify_one();
    }

    pub fn window_size(&self) -> (u32, u32) {
        self.sizes().window
    }

    pub fn video_size(&self) -> (u32, u32) {
        self.sizes().video
    }

    pub fn quit(&self) {
        self.sizes().quit = true;
        self.wake.notify_one();
    }
}

/// A window handle the render thread may use. DXGI allows presenting to a window from any thread.
#[derive(Clone, Copy)]
pub struct WindowHandle(pub isize);

pub fn spawn(
    window: WindowHandle,
    runtime: tokio::runtime::Handle,
    frames: mpsc::Receiver<VideoFrame>,
    input: InputSender,
    stream: StreamInfo,
    shared: Arc<Shared>,
    failed: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("macstream-render".into())
        .spawn(move || {
            if let Err(error) = render(window, &runtime, frames, &input, stream, &shared) {
                failed(format!("{error:#}"));
            }
        })
}

enum Wake {
    Frame(Option<VideoFrame>),
    Poke,
}

fn render(
    window: WindowHandle,
    runtime: &tokio::runtime::Handle,
    mut frames: mpsc::Receiver<VideoFrame>,
    input: &InputSender,
    stream: StreamInfo,
    shared: &Shared,
) -> Result<()> {
    super::start_media(COINIT_MULTITHREADED)?;
    let device = Device::new()?;
    let mut screen = Screen::new(&device, window)?;
    let mut decoder = Decoder::new(&device.device, stream.codec, (stream.width, stream.height))?;
    let mut converter = Converter::new(&device.device, &device.context)?;
    let mut last: Option<Picture> = None;
    let mut waiting_for_keyframe = true;
    let mut presented = 0u64;
    loop {
        let wake = runtime.block_on(async {
            tokio::select! {
                frame = frames.recv() => Wake::Frame(frame),
                () = shared.wake.notified() => Wake::Poke,
            }
        });
        if shared.sizes().quit {
            break;
        }
        match wake {
            Wake::Frame(None) => break,
            Wake::Poke => {}
            Wake::Frame(Some(frame)) => {
                if frame.codec != decoder.codec {
                    decoder = Decoder::new(&device.device, frame.codec, shared.video_size())?;
                    waiting_for_keyframe = true;
                }
                if waiting_for_keyframe && !frame.keyframe {
                    continue;
                }
                let mut newest = None;
                let decoded = decoder.decode(
                    &frame.data,
                    frame.capture_us,
                    frame.keyframe,
                    &mut |picture| {
                        newest = Some(picture);
                    },
                );
                if let Err(error) = decoded {
                    warn!("{error:#}; waiting for a keyframe");
                    decoder.flush();
                    input.request_keyframe();
                    waiting_for_keyframe = true;
                    continue;
                }
                waiting_for_keyframe = false;
                if let Some(picture) = newest {
                    let visible = picture.format.visible;
                    shared.sizes().video = (
                        (visible.right - visible.left) as u32,
                        (visible.bottom - visible.top) as u32,
                    );
                    last = Some(picture);
                }
            }
        }
        if screen.present(shared.window_size(), last.as_ref(), &mut converter)? {
            presented += 1;
            if presented == 1 {
                tracing::debug!("first picture presented");
            }
        }
    }
    tracing::debug!(presented, "render thread finished");
    Ok(())
}

struct Screen {
    swap_chain: IDXGISwapChain1,
    size: (u32, u32),
    tearing: bool,
}

impl Screen {
    fn new(device: &Device, window: WindowHandle) -> Result<Self> {
        let hwnd = HWND(window.0 as *mut _);
        // SAFETY: COM calls on live interfaces; the feature check writes one BOOL.
        unsafe {
            let dxgi: IDXGIDevice = device.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let tearing = factory.cast::<IDXGIFactory5>().is_ok_and(|factory| {
                let mut allowed = BOOL(0);
                factory
                    .CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut allowed as *mut BOOL).cast(),
                        std::mem::size_of::<BOOL>() as u32,
                    )
                    .is_ok()
                    && allowed.as_bool()
            });
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: if tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                },
                ..Default::default()
            };
            let swap_chain = factory
                .CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)
                .context("could not create the window's swap chain")?;
            // Alt+Enter belongs to the Mac.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            // One frame in flight: queueing more would add a frame of latency each.
            dxgi.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let desc = swap_chain.GetDesc1()?;
            Ok(Self {
                swap_chain,
                size: (desc.Width, desc.Height),
                tearing,
            })
        }
    }

    /// Draws `picture` scaled into the window and shows it; says whether anything was shown.
    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        converter: &mut Converter,
    ) -> Result<bool> {
        if window.0 == 0 || window.1 == 0 {
            return Ok(false);
        }
        // SAFETY: COM calls on the live swap chain; no view on its buffers outlives this call,
        // which ResizeBuffers requires.
        unsafe {
            if window != self.size {
                let flags = if self.tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                };
                self.swap_chain
                    .ResizeBuffers(
                        0,
                        window.0,
                        window.1,
                        DXGI_FORMAT_UNKNOWN,
                        windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(flags as i32),
                    )
                    .context("could not resize the window's buffers")?;
                self.size = window;
            }
            let Some(picture) = picture else {
                return Ok(false);
            };
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let view = converter.output_view(&back, self.size, texture_size(&picture.texture))?;
            let visible = picture.format.visible;
            let dest = letterbox(
                self.size.0,
                self.size.1,
                (visible.right - visible.left) as u32,
                (visible.bottom - visible.top) as u32,
            );
            converter.draw(picture, &view, self.size, dest)?;
            drop(view);
            let flags = if self.tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            self.swap_chain
                .Present(0, flags)
                .ok()
                .context("could not present")?;
            Ok(true)
        }
    }
}
