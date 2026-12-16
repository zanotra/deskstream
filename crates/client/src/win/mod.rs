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
use macstream_net::client::SessionOptions;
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

use crate::data::Data;
use crate::decoding::Decoding;
use crate::fidelity::{Fidelity, mean_rgb};
use crate::geometry::letterbox;
use crate::stats::Startup;
use crate::{Ended, View};

/// What the GPU on `gpu` decodes and shows, and each format's frame limit at `screen`.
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

pub fn connect(
    data: &Data,
    host: KnownHost,
    runtime: tokio::runtime::Runtime,
    view: View,
) -> Result<Ended> {
    let mut startup = Startup::new(Instant::now());
    window::enable_dpi_awareness();
    let screen = monitor::primary()?;
    let identity = data.identity()?;
    let settings = data.audio()?;
    let verdicts = wasapi::Verdicts::load(data);
    if settings.sound {
        // Alongside the handshake and the GPU's setup.
        sound::prepare(&verdicts);
    }
    let size = (screen.width, screen.height);
    // The hello says what the GPU decodes, which takes making the GPU device to find out, and
    // that outlasts the handshake. What was measured last time on this GPU, driver and screen
    // goes in the hello instead, and the device thread measures again for the next session.
    // The device itself is needed only once the host has started its capture; frames that
    // arrive before the renderer is ready wait in the session's startup queue.
    let cached = data.decoding().unwrap_or_else(|error| {
        tracing::warn!("{error:#}");
        Decoding::default()
    });
    let (last, kept) = (cached.clone(), data.clone());
    let (gpu_tx, gpu_rx) = tokio::sync::oneshot::channel();
    let (measured_tx, measured_rx) = tokio::sync::oneshot::channel();
    let device = std::thread::Builder::new()
        .name("macstream-device".into())
        .spawn(move || {
            let gpu = d3d::adapter_identity().unwrap_or_else(|error| {
                tracing::warn!("could not identify the GPU: {error:#}");
                String::new()
            });
            // Fails only once connecting already failed.
            let _ = gpu_tx.send(gpu.clone());
            let device = d3d::Device::new();
            let made = Instant::now();
            let measured = match &device {
                Ok(device) => measure(device, gpu, size),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            // Kept whatever becomes of this session, so a retry never repeats a stale hello.
            if let Ok(measured) = &measured
                && *measured != last
                && !measured.gpu.is_empty()
                && let Err(error) = kept.set_decoding(measured)
            {
                tracing::warn!("could not keep what the GPU decodes: {error:#}");
            }
            // Nobody waits for it when the hello used last time's.
            let _ = measured_tx.send(
                measured
                    .as_ref()
                    .map(|measured| (measured.clone(), Instant::now()))
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
            );
            (device, made, measured)
        })
        .context("could not start making the GPU device")?;
    eprintln!("Connecting to {} at {}...", host.name, host.address);
    let connected = runtime.block_on(async {
        let connected = macstream_net::client::connect(&identity, &host)
            .await
            .with_context(|| format!("could not connect to {}", host.name))?;
        startup.handshake_ms = startup.at(Instant::now());
        // Finding the devices takes milliseconds, which making the GPU device outlasts.
        let offered = ClientAudio {
            sound: settings.sound && sound::has_output(),
            microphone: settings.microphone && microphone::has_input(),
        };
        if settings.sound && !offered.sound {
            eprintln!("Windows has no sound output device, so this session has no sound.");
        }
        if settings.microphone && !offered.microphone {
            eprintln!("Windows has no microphone, so this session sends none.");
        }
        let gpu = gpu_rx.await.context("making the GPU device crashed")?;
        let cached = cached
            .fits(&gpu, size)
            .then(|| cached.offer(view.format).ok())
            .flatten();
        let (formats, limit) = match cached {
            Some(offer) => {
                startup.codecs_ms = startup.at(Instant::now());
                offer
            }
            None => {
                let (measured, listed) = measured_rx
                    .await
                    .context("making the GPU device crashed")??;
                startup.codecs_ms = startup.at(listed);
                measured.offer(view.format)?
            }
        };
        let options = SessionOptions {
            formats,
            max_frame_bytes: view.max_frame_bytes.or(limit),
            max_width: screen.width,
            max_height: screen.height,
            max_fps: screen.refresh,
            audio: offered,
            sharing: host.sharing(),
            clipboard: macstream_clipboard::system(),
            display: view.display,
        };
        let (session, incoming) = connected
            .start(options)
            .await
            .with_context(|| format!("could not start a session with {}", host.name))?;
        anyhow::Ok((session, incoming, offered))
    });
    let accepted = Instant::now();
    // Joined even when connecting failed, so the measurement is saved before the process exits
    // and a retry after a refusal offers what the GPU decodes now.
    let joined = device.join();
    let (session, incoming, offered) = connected?;
    startup.accepted_ms = startup.at(accepted);
    let (device, made, measured) =
        joined.map_err(|_| anyhow::anyhow!("making the GPU device crashed"))?;
    let device = device?;
    startup.device_ms = startup.at(made);
    let measured = measured.context("could not find out what the GPU decodes")?;
    // The window thread is single-threaded COM, which clipboard and drag and drop will need.
    // SAFETY: plain initialization call; S_FALSE (already initialized) counts as success.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .context("could not initialize COM")?;
    let stream = *session.stream.borrow();
    if !measured.decodes(stream.format) {
        session.close();
        anyhow::bail!(
            "this PC no longer decodes {}, which it offered from what it measured last time; \
             connect again",
            stream.format.name()
        );
    }
    let shown = crate::displays::label(&session.displays.borrow(), stream.display)
        .map_or_else(String::new, |display| format!(" of {display}"));
    eprintln!(
        "Connected to {}: {} {}x{} at {} fps{shown}.",
        session.host_name,
        stream.format.name(),
        stream.width,
        stream.height,
        stream.fps
    );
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
            )
        })
        .transpose()?;
    let microphone = session
        .microphone
        .clone()
        .map(|sender| microphone::MicrophoneCapture::start(sender, verdicts))
        .transpose()?;
    let feed = render::Feed {
        frames: incoming.frames,
        input: session.input.clone(),
        clock: Arc::clone(&session.clock),
        video_bytes: Arc::clone(&session.video_bytes),
        stream: session.stream.clone(),
        displays: session.displays.clone(),
        startup,
        sound: speaker.as_ref().map(|speaker| speaker.sound().clone()),
        microphone: microphone
            .as_ref()
            .map(|capture| capture.microphone().clone()),
        sharing: session.sharing.watch(),
    };
    let outcome = window::run(&runtime, &session, device, feed, view);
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
    let bytes =
        std::fs::read(file).with_context(|| format!("could not read {}", file.display()))?;
    let units = crate::annexb::access_units(&bytes, codec);
    anyhow::ensure!(
        !units.is_empty(),
        "{} holds no {} pictures",
        file.display(),
        codec.name()
    );
    let reference = reference
        .map(|path| {
            std::fs::read(path).with_context(|| format!("could not read {}", path.display()))
        })
        .transpose()?;

    let mut decoder = decoder::Decoder::new(&device.device, codec)?;
    let mut converter = convert::Converter::new(&device.device, &device.context)?;
    let mut target = None;
    let mut fidelity = Fidelity::default();
    let mut decoded = 0usize;
    let mut immediate = 0usize;
    let mut slowest = Duration::ZERO;
    let mut decoding = Duration::ZERO;
    let mut last_rgba = Vec::new();
    let mut last_format = None;
    // Each texture format in the order they came: a stream can switch at a keyframe.
    let mut textures: Vec<String> = Vec::new();
    for unit in &units {
        let mut pictures = Vec::new();
        let call = Instant::now();
        decoder.decode(unit.data, unit.keyframe, &mut |picture| {
            pictures.push(picture)
        })?;
        let took = call.elapsed();
        decoding += took;
        slowest = slowest.max(took);
        if !pictures.is_empty() {
            immediate += 1;
        }
        // Converted and read back outside the timing, which is the decoder's alone.
        for picture in pictures {
            let visible = picture.format.visible;
            let size = (
                (visible.right - visible.left) as u32,
                (visible.bottom - visible.top) as u32,
            );
            let target = match &target {
                Some((texture, at)) if *at == size => texture,
                _ => &target.insert((render_target(&device, size)?, size)).0,
            };
            let rgba = to_rgba(&device, &mut converter, &picture, target, size)?;
            if let Some(reference) = &reference {
                let length = rgba.len();
                anyhow::ensure!(
                    reference.len() % length == 0,
                    "the reference is not whole {}x{} RGBA pictures",
                    size.0,
                    size.1
                );
                if let Some(source) = reference.get(decoded * length..(decoded + 1) * length) {
                    fidelity.add(source, &rgba);
                }
            }
            let texture = texture_format(&picture.texture);
            if textures.last() != Some(&texture) {
                textures.push(texture);
            }
            last_format = Some((picture.format, size));
            last_rgba = rgba;
            decoded += 1;
        }
    }
    let (format, size) = last_format.context("the decoder produced no pictures")?;
    println!(
        "decoded {decoded} pictures from {} access units in {:.1} ms",
        units.len(),
        decoding.as_secs_f64() * 1e3
    );
    println!(
        "{immediate} of {} access units gave a picture straight away",
        units.len()
    );
    println!(
        "mean {:.2} ms, slowest {:.2} ms per access unit",
        decoding.as_secs_f64() * 1e3 / units.len() as f64,
        slowest.as_secs_f64() * 1e3
    );
    println!(
        "pictures {}x{} in {} textures, {} range, {}",
        size.0,
        size.1,
        textures.join(", then "),
        if format.full_range { "full" } else { "video" },
        if format.bt601 { "BT.601" } else { "BT.709" }
    );
    let largest = units.iter().map(|unit| unit.data.len()).max().unwrap_or(0);
    let limit = decodable
        .into_iter()
        .filter(|format| format.codec() == codec)
        .filter_map(|format| frame_limit(&device, format, size))
        .min();
    match limit {
        Some(limit) => println!(
            "largest access unit {largest} bytes; at {}x{} the decoder takes up to {limit}",
            size.0, size.1
        ),
        None => println!("largest access unit {largest} bytes"),
    }
    let [r, g, b] = mean_rgb(&last_rgba);
    println!("last picture in RGB: mean R {r:.2} G {g:.2} B {b:.2}");
    if reference.is_some() {
        anyhow::ensure!(
            fidelity.pictures() > 0,
            "the reference holds no picture of this size"
        );
        println!("against the reference: {fidelity}");
    }
    Ok(())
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
