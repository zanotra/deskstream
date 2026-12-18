//! Everything that needs Windows: decoding, presenting, playing sound, the window and input
//! capture.

mod convert;
mod cursor;
mod d3d;
mod decoder;
mod microphone;
mod monitor;
mod overlay;
mod render;
mod sound;
mod wasapi;
mod window;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use macstream_net::store::KnownHost;
use macstream_proto::audio::ClientAudio;
use macstream_proto::control::{Codec, VideoFormat};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_Y410, DXGI_FORMAT_Y416, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};

use crate::annexb::AccessUnit;
use crate::data::Data;
use crate::decode_test::TestDecoder;
use crate::decoding::Decoding;
use crate::geometry::letterbox;
use crate::render::{Audio, Feed};
use crate::session::{self, Gpu};
use crate::settings::{DeviceList, MadeDisplays};
use crate::stats::{MicrophoneState, SoundState, Startup};
use crate::{Ended, View};

/// The GPU through Direct3D 11.
struct D3d;

impl Gpu for D3d {
    type Device = d3d::Device;

    fn identity() -> Result<String> {
        d3d::adapter_identity()
    }

    fn device() -> Result<d3d::Device> {
        d3d::Device::new()
    }

    fn measure(device: &d3d::Device, gpu: String, screen: (u32, u32)) -> Result<Decoding> {
        let formats = decoder::decodable_formats(&device.device)?
            .into_iter()
            .map(|format| (format, frame_limit(device, format, screen)))
            .collect();
        Ok(Decoding {
            gpu,
            screen,
            formats,
        })
    }
}

/// The most bytes one frame of `format` at `screen` may take, or None when the GPU will not
/// say, so the host sends frames of any size.
fn frame_limit(device: &d3d::Device, format: VideoFormat, screen: (u32, u32)) -> Option<u32> {
    decoder::frame_limit(device, format, screen.0, screen.1)
        .map_err(|error| {
            tracing::warn!(
                format = format.name(),
                "could not measure the decoder's frame limit: {error:#}"
            );
        })
        .ok()
}

/// The session's sound and microphone, for a window's render thread.
struct WinAudio {
    sound: Option<sound::Sound>,
    microphone: Option<microphone::Microphone>,
    /// Whether the sound keeps in step with this window's picture: one window's only.
    syncs: bool,
}

impl Audio for WinAudio {
    fn sound(&self) -> SoundState {
        self.sound
            .as_ref()
            .map_or(SoundState::Off, sound::Sound::state)
    }

    fn microphone(&self) -> MicrophoneState {
        self.microphone
            .as_ref()
            .map_or(MicrophoneState::Off, microphone::Microphone::state)
    }

    fn sync_to(&self, total_us: u64) {
        if let Some(sound) = self.sound.as_ref().filter(|_| self.syncs) {
            sound.sync_to(total_us);
        }
    }
}

/// The outputs and microphones Windows has, by id and name, for Settings to choose from.
pub fn sound_devices() -> Result<(DeviceList, DeviceList)> {
    Ok((sound::outputs()?, microphone::inputs()?))
}

pub fn connect(
    data: &Data,
    host: KnownHost,
    runtime: tokio::runtime::Runtime,
    view: View,
) -> Result<Ended> {
    let startup = Startup::new(Instant::now());
    window::enable_dpi_awareness();
    let monitor = monitor::under_pointer()?;
    let settings = &view.settings;
    let monitors = match settings.made_displays {
        MadeDisplays::PerMonitor => monitor::all(&monitor),
        _ => vec![monitor],
    };
    let screens: Vec<session::Screen> = monitors.iter().map(|monitor| monitor.screen).collect();
    let make = crate::displays::to_make(settings.made_displays, &screens);
    let asked = make.len();
    let verdicts = wasapi::Verdicts::load(data);
    if settings.sound.play {
        // Alongside the handshake and the GPU's setup.
        sound::prepare(&verdicts, &settings.sound.speaker);
    }
    let opened = session::open::<D3d>(
        data,
        &host,
        &runtime,
        &view,
        monitor.screen,
        make,
        startup,
        || {
            // Finding the devices takes milliseconds, which making the GPU device outlasts.
            let offered = ClientAudio {
                sound: settings.sound.play && sound::has_output(),
                microphone: settings.sound.microphone && microphone::has_input(),
            };
            if settings.sound.play && !offered.sound {
                eprintln!("Windows has no sound output device, so this session has no sound.");
            }
            if settings.sound.microphone && !offered.microphone {
                eprintln!("Windows has no microphone, so this session sends none.");
            }
            offered
        },
        macstream_clipboard::system(),
    )?;
    let session::Opened {
        session,
        incoming,
        device,
        offered,
        videos,
        fit,
        startup,
    } = opened;
    let session = Arc::new(session);
    // The window thread is single-threaded COM, which clipboard and drag and drop will need.
    // SAFETY: plain initialization call; S_FALSE (already initialized) counts as success.
    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
        session.close();
        return Err(error).context("could not initialize COM");
    }
    if offered.sound && !session.audio.sound {
        eprintln!("{} sends no sound.", session.host_name);
    }
    if offered.microphone && !session.audio.microphone {
        eprintln!(
            "{} takes no microphone: it needs BlackHole installed.",
            session.host_name
        );
    }
    let speaker = session
        .audio
        .sound
        .then(|| {
            sound::Speaker::start(
                runtime.handle(),
                incoming.sound,
                Arc::clone(&session.clock),
                session.input.clone(),
                verdicts.clone(),
                settings.sound.speaker.clone(),
                settings.sound.delay,
            )
        })
        .transpose()?;
    let microphone = session
        .microphone
        .clone()
        .map(|sender| {
            microphone::MicrophoneCapture::start(
                sender,
                verdicts,
                settings.sound.microphone_device.clone(),
            )
        })
        .transpose()?;
    let sound = speaker.as_ref().map(|speaker| speaker.sound().clone());
    let mic = microphone
        .as_ref()
        .map(|capture| capture.microphone().clone());
    let made = session.makes_displays.then(|| {
        crate::displays::sized_to(
            (monitor.screen.width, monitor.screen.height),
            monitor.screen.refresh,
        )
    });
    let feed = Feed {
        host_name: session.host_name.clone(),
        frames: incoming.frames,
        input: session.input.clone(),
        clock: Arc::clone(&session.clock),
        video_bytes: Arc::clone(&session.video_bytes),
        stream: session.stream.clone(),
        displays: session.displays.clone(),
        startup,
        audio: Box::new(WinAudio {
            sound: sound.clone(),
            microphone: mic.clone(),
            syncs: true,
        }),
        sharing: Some(session.sharing.watch()),
        tells_sharing: true,
        overlay: settings.overlay,
        notice: crate::displays::made_notice(asked, session.makes_displays, &session.made),
        offers: crate::menu::Offers {
            displays: true,
            new_display: made.is_some(),
            windows: true,
            remove: true,
        },
        refused: session.refused.clone(),
        moved: session.moved.clone(),
        windows: Arc::new(crate::windows::Windows::new(session.stream.clone())),
    };
    // A display made for a monitor opens on it; one of a set shape beside the session's window.
    let per_monitor = settings.made_displays == MadeDisplays::PerMonitor;
    let made_for = session
        .made
        .iter()
        .enumerate()
        .filter_map(|(at, id)| {
            let monitor = monitors.get(at).copied().filter(|_| per_monitor);
            Some(((*id)?, monitor))
        })
        .collect();
    let outcome = window::run(
        &runtime,
        window::Start {
            session: Arc::clone(&session),
            device,
            feed,
            view,
            work_area: monitor.work_area,
            sound,
            microphone: mic,
            made,
            videos,
            fit,
            made_for,
        },
        data,
    );
    drop(microphone);
    drop(speaker);
    session.close();
    runtime.shutdown_timeout(Duration::from_secs(1));
    outcome
}

/// Decodes `file` as a session would, reports how fast, and with `reference` how closely the
/// pictures the window would show match their source.
pub fn decode_test(file: &Path, codec: Codec, reference: Option<&Path>) -> Result<()> {
    let device = d3d::Device::new()?;
    let decodable = decoder::decodable_formats(&device.device)?;
    println!("this PC decodes {}", VideoFormat::names(&decodable));
    let mut test = WinTest {
        decoder: decoder::Decoder::new(&device.device, codec)?,
        converter: convert::Converter::new(&device.device, &device.context)?,
        device,
        target: None,
        decodable,
        codec,
    };
    crate::decode_test::run(&mut test, file, codec, reference)
}

struct WinTest {
    device: d3d::Device,
    decoder: decoder::Decoder,
    converter: convert::Converter,
    target: Option<(ID3D11Texture2D, (u32, u32))>,
    decodable: Vec<VideoFormat>,
    codec: Codec,
}

impl TestDecoder for WinTest {
    type Picture = decoder::Picture;

    fn decode(&mut self, unit: &AccessUnit) -> Result<Vec<decoder::Picture>> {
        let mut pictures = Vec::new();
        self.decoder
            .decode(unit.data, unit.keyframe, &mut |picture| {
                pictures.push(picture)
            })?;
        Ok(pictures)
    }

    fn to_rgba(&mut self, picture: &decoder::Picture) -> Result<((u32, u32), Vec<u8>)> {
        let visible = picture.format.visible;
        let size = (
            (visible.right - visible.left) as u32,
            (visible.bottom - visible.top) as u32,
        );
        let target = match &self.target {
            Some((texture, at)) if *at == size => texture.clone(),
            _ => {
                let texture = render_target(&self.device, size)?;
                self.target = Some((texture.clone(), size));
                texture
            }
        };
        let rgba = to_rgba(&self.device, &mut self.converter, picture, &target, size)?;
        Ok((size, rgba))
    }

    fn storage(&self, picture: &decoder::Picture) -> String {
        format!("{} textures", texture_format(&picture.texture))
    }

    fn colour(&self, picture: &decoder::Picture) -> String {
        format!(
            "{} range, {}",
            if picture.format.full_range {
                "full"
            } else {
                "video"
            },
            if picture.format.bt601 {
                "BT.601"
            } else {
                "BT.709"
            }
        )
    }

    fn frame_limit(&self, size: (u32, u32)) -> Option<u32> {
        self.decodable
            .iter()
            .filter(|format| format.codec() == self.codec)
            .filter_map(|&format| frame_limit(&self.device, format, size))
            .min()
    }
}

/// The name of a decoder texture's format, for reports.
fn texture_format(texture: &ID3D11Texture2D) -> String {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc writes the description of a live texture.
    unsafe { texture.GetDesc(&mut desc) };
    let names: [(DXGI_FORMAT, &str); 5] = [
        (DXGI_FORMAT_NV12, "NV12 (8-bit 4:2:0)"),
        (DXGI_FORMAT_P010, "P010 (10-bit 4:2:0)"),
        (DXGI_FORMAT_AYUV, "AYUV (8-bit 4:4:4)"),
        (DXGI_FORMAT_Y410, "Y410 (10-bit 4:4:4)"),
        (DXGI_FORMAT_Y416, "Y416 (16-bit 4:4:4)"),
    ];
    names
        .iter()
        .find(|(format, _)| *format == desc.Format)
        .map_or_else(
            || format!("DXGI format {}", desc.Format.0),
            |(_, name)| (*name).to_owned(),
        )
}

/// Converts `picture` to RGB the way the window does and reads it back as tightly packed RGBA.
fn to_rgba(
    device: &d3d::Device,
    converter: &mut convert::Converter,
    picture: &decoder::Picture,
    target: &ID3D11Texture2D,
    (width, height): (u32, u32),
) -> Result<Vec<u8>> {
    let view = converter.output_view(
        target,
        (width, height),
        convert::texture_size(&picture.texture),
    )?;
    converter.draw(
        picture,
        &view,
        (width, height),
        letterbox(width, height, width, height),
    )?;
    read_back(device, target, 0, |rows, pitch| {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height as usize {
            for bgra in rows[y * pitch..][..width as usize * 4].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[bgra[2], bgra[1], bgra[0], 255]);
            }
        }
        rgba
    })
}

fn render_target(device: &d3d::Device, (width, height): (u32, u32)) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: valid description and out pointer.
    unsafe {
        device
            .device
            .CreateTexture2D(&desc, None, Some(&mut texture))
    }
    .context("could not create a render target")?;
    texture.context("no render target")
}

/// Copies one slice of `source` into a CPU-readable texture and hands its rows to `read`.
fn read_back<T>(
    device: &d3d::Device,
    source: &ID3D11Texture2D,
    index: u32,
    read: impl FnOnce(&[u8], usize) -> T,
) -> Result<T> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: COM calls on live interfaces; the mapped memory is read only while mapped.
    unsafe {
        source.GetDesc(&mut desc);
        desc.ArraySize = 1;
        desc.MipLevels = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        device
            .device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .context("could not create a staging texture")?;
        let staging = staging.context("no staging texture")?;
        device
            .context
            .CopySubresourceRegion(&staging, 0, 0, 0, 0, source, index, None);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        device
            .context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("could not read the texture back")?;
        let pitch = mapped.RowPitch as usize;
        let rows =
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * desc.Height as usize);
        let result = read(rows, pitch);
        device.context.Unmap(&staging, 0);
        Ok(result)
    }
}
