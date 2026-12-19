//! Everything that needs macOS: decoding with VideoToolbox, presenting with Metal, playing
//! sound, the AppKit window and input capture.

mod cf;
mod convert;
mod cursor;
mod decoder;
mod probe;
mod render;
mod sound;
mod tap;
mod window;

use std::ffi::c_void;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskstream_net::store::KnownHost;
use deskstream_proto::audio::ClientAudio;
use deskstream_proto::control::{Codec, VideoFormat};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CFString};
use objc2_foundation::NSProcessInfo;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandQueue, MTLCreateSystemDefaultDevice, MTLDevice, MTLOrigin,
    MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage,
};

use crate::annexb::AccessUnit;
use crate::data::Data;
use crate::decode_test::TestDecoder;
use crate::decoding::Decoding;
use crate::render::{Audio, Feed};
use crate::session::{self, Gpu};
use crate::settings::DeviceList;
use crate::stats::{MicrophoneState, SoundState, Startup};
use crate::{Ended, View};

/// The GPU through Metal, and VideoToolbox's hardware decoders.
struct Metal;

impl Gpu for Metal {
    type Device = Retained<ProtocolObject<dyn MTLDevice>>;

    fn identity() -> Result<String> {
        let device = MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")?;
        // The decoders come with macOS, so its version stands for the driver's.
        Ok(format!(
            "{} on macOS {}",
            device.name(),
            NSProcessInfo::processInfo().operatingSystemVersionString()
        ))
    }

    fn device() -> Result<Self::Device> {
        MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")
    }

    fn measure(_device: &Self::Device, gpu: String, screen: (u32, u32)) -> Result<Decoding> {
        // VideoToolbox takes frames of any size.
        let formats = probe::decodable_formats()
            .into_iter()
            .map(|format| (format, None))
            .collect();
        Ok(Decoding {
            gpu,
            screen,
            formats,
        })
    }
}

/// The session's sound, for the window's render thread.
struct MacAudio {
    sound: Option<sound::Sound>,
}

impl Audio for MacAudio {
    fn sound(&self) -> SoundState {
        self.sound
            .as_ref()
            .map_or(SoundState::Off, sound::Sound::state)
    }

    fn microphone(&self) -> MicrophoneState {
        MicrophoneState::Off
    }

    fn sync_to(&self, total_us: u64) {
        if let Some(sound) = &self.sound {
            sound.sync_to(total_us);
        }
    }
}

/// The outputs macOS has, by id and name, for Settings to choose from.
pub fn sound_devices() -> Result<(DeviceList, DeviceList)> {
    Ok((sound::outputs()?, Vec::new()))
}

pub fn connect(
    data: &Data,
    host: KnownHost,
    runtime: tokio::runtime::Runtime,
    view: View,
) -> Result<Ended> {
    let mtm = MainThreadMarker::new().context("a session runs on the main thread")?;
    let startup = Startup::new(Instant::now());
    let screen = window::pointer_screen(mtm)?;
    let settings = &view.settings;
    let opened = session::open::<Metal>(
        data,
        &host,
        &runtime,
        &view,
        screen.size,
        // Only the Windows client asks for made displays so far.
        Vec::new(),
        startup,
        || {
            let offered = ClientAudio {
                sound: settings.sound.play && sound::has_output(),
                microphone: false,
            };
            if settings.sound.play && !offered.sound {
                eprintln!("macOS has no sound output device, so this session has no sound.");
            }
            offered
        },
        deskstream_clipboard::system(),
    )?;
    if opened.offered.sound && !opened.session.audio.sound {
        eprintln!("{} sends no sound.", opened.session.host_name);
    }
    let speaker = opened
        .session
        .audio
        .sound
        .then(|| {
            sound::Speaker::start(
                runtime.handle(),
                opened.incoming.sound,
                Arc::clone(&opened.session.clock),
                opened.session.input.clone(),
                settings.sound.speaker.clone(),
                settings.sound.delay,
            )
        })
        .transpose()?;
    let sound = speaker.as_ref().map(|speaker| speaker.sound().clone());
    let feed = Feed {
        host_name: opened.session.host_name.clone(),
        frames: opened.incoming.frames,
        input: opened.session.input.clone(),
        clock: Arc::clone(&opened.session.clock),
        video_bytes: Arc::clone(&opened.session.video_bytes),
        stream: opened.session.stream.clone(),
        displays: opened.session.displays.clone(),
        startup: opened.startup,
        audio: Box::new(MacAudio {
            sound: sound.clone(),
        }),
        sharing: Some(opened.session.sharing.watch()),
        tells_sharing: true,
        overlay: settings.overlay,
        notice: None,
        offers: crate::menu::Offers {
            displays: true,
            // A Mac session neither asks for a made display nor removes one.
            new_display: false,
            windows: false,
            remove: false,
        },
        refused: opened.session.refused.clone(),
        moved: opened.session.moved.clone(),
        windows: Arc::new(crate::windows::Windows::new(opened.session.stream.clone())),
    };
    let outcome = window::run(
        mtm,
        &runtime,
        &opened.session,
        opened.device,
        feed,
        view,
        screen,
        sound,
        opened.videos,
        data,
    );
    drop(speaker);
    opened.session.close();
    runtime.shutdown_timeout(Duration::from_secs(1));
    outcome
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyComputerName(store: *const c_void, encoding: *mut u32) -> *mut CFString;
}

/// The name people gave this Mac in System Settings, which hosts show for it once paired.
pub fn computer_name() -> Option<String> {
    // SAFETY: a null store asks for the system's; the result is a +1 CFString or null.
    let name = unsafe { SCDynamicStoreCopyComputerName(ptr::null(), ptr::null_mut()) };
    NonNull::new(name)
        // SAFETY: the copy is ours to release.
        .map(|name| unsafe { CFRetained::from_raw(name) }.to_string())
        .filter(|name| !name.is_empty())
}

/// Decodes `file` as a session would, reports how fast, and with `reference` how closely the
/// pictures the window would show match their source.
pub fn decode_test(file: &Path, codec: Codec, reference: Option<&Path>) -> Result<()> {
    let decodable = probe::decodable_formats();
    println!("this Mac decodes {}", VideoFormat::names(&decodable));
    let device = MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")?;
    let mut test = MacTest {
        converter: convert::Converter::new(&device)?,
        device,
        decoder: decoder::Decoder::new(codec),
        target: None,
    };
    crate::decode_test::run(&mut test, file, codec, reference)
}

struct MacTest {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    decoder: decoder::Decoder,
    converter: convert::Converter,
    target: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
}

impl TestDecoder for MacTest {
    type Picture = decoder::Picture;

    fn decode(&mut self, unit: &AccessUnit) -> Result<Vec<decoder::Picture>> {
        Ok(self.decoder.decode(unit.data)?.into_iter().collect())
    }

    fn to_rgba(&mut self, picture: &decoder::Picture) -> Result<((u32, u32), Vec<u8>)> {
        let size = picture.size;
        let target = match &self.target {
            Some(texture)
                if (texture.width(), texture.height()) == (size.0 as usize, size.1 as usize) =>
            {
                texture.clone()
            }
            _ => {
                let texture = render_target(&self.device, size)?;
                self.target = Some(texture.clone());
                texture
            }
        };
        Ok((size, to_rgba(&self.converter, picture, &target)?))
    }

    fn storage(&self, picture: &decoder::Picture) -> String {
        format!("{} pixel buffers", picture.layout.name)
    }

    fn colour(&self, picture: &decoder::Picture) -> String {
        format!(
            "{} range, {}",
            if picture.samples.full_range {
                "full"
            } else {
                "video"
            },
            picture.samples.matrix.name()
        )
    }

    // VideoToolbox takes access units of any size.
    fn frame_limit(&self, _size: (u32, u32)) -> Option<u32> {
        None
    }
}

/// A BGRA texture the CPU can read, to draw pictures into as the window would.
fn render_target(
    device: &ProtocolObject<dyn MTLDevice>,
    (width, height): (u32, u32),
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>> {
    // SAFETY: a plain descriptor for a 2D texture of a supported format.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    descriptor.setUsage(MTLTextureUsage::RenderTarget);
    descriptor.setStorageMode(MTLStorageMode::Shared);
    device
        .newTextureWithDescriptor(&descriptor)
        .context("Metal made no render target")
}

/// Draws `picture` into `target` the way the window does and reads it back as tightly packed
/// RGBA.
fn to_rgba(
    converter: &convert::Converter,
    picture: &decoder::Picture,
    target: &ProtocolObject<dyn MTLTexture>,
) -> Result<Vec<u8>> {
    let commands = converter
        .queue
        .commandBuffer()
        .context("Metal made no command buffer")?;
    let textures = converter.draw(&commands, picture, target)?;
    commands.commit();
    commands.waitUntilCompleted();
    drop(textures);
    if let Some(error) = commands.error() {
        anyhow::bail!("drawing the picture failed: {error}");
    }
    let (width, height) = (target.width(), target.height());
    let mut bgra = vec![0u8; width * height * 4];
    // SAFETY: the buffer holds the whole texture at 4 bytes a pixel, and the GPU is done with it.
    unsafe {
        target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
            NonNull::new(bgra.as_mut_ptr().cast()).context("no pixels")?,
            width * 4,
            MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            },
            0,
        );
    }
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(bgra)
}
