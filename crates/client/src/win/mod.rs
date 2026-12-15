//! Everything that needs Windows: decoding, presenting, playing sound, the window and input
//! capture.

mod convert;
mod cursor;
mod d3d;
mod decoder;
mod monitor;
mod overlay;
mod render;
mod sound;
mod window;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use macstream_net::client::SessionOptions;
use macstream_net::store::KnownHost;
use macstream_proto::audio::ClientAudio;
use macstream_proto::control::Codec;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{
    COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx,
};

use crate::data::Data;
use crate::geometry::letterbox;
use crate::stats::Startup;
use crate::{Ended, View};

/// Joins this thread to COM and starts Media Foundation, which both need once per thread and
/// process respectively; repeating them is harmless.
fn start_media(apartment: COINIT) -> Result<()> {
    // SAFETY: plain initialization calls. S_FALSE (already initialized) counts as success.
    unsafe {
        CoInitializeEx(None, apartment)
            .ok()
            .context("could not initialize COM")?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("could not start Media Foundation")?;
    }
    Ok(())
}

pub fn connect(
    data: &Data,
    host: KnownHost,
    runtime: tokio::runtime::Runtime,
    view: View,
) -> Result<Ended> {
    let mut startup = Startup::new(Instant::now());
    // Media Foundation with the decoder list the session's hello needs, and the GPU device, each
    // take longer than the handshake, so they run beside it and each other. The device is needed
    // only once the host has started its capture; frames that arrive before the renderer is
    // ready wait in the session's startup queue.
    let (codecs_tx, codecs_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("macstream-codecs".into())
        .spawn(move || {
            let codecs = start_media(COINIT_MULTITHREADED)
                .map(|()| (decoder::available_codecs(), Instant::now()));
            // Fails only once connecting already failed.
            let _ = codecs_tx.send(codecs);
        })
        .context("could not start listing the decoders")?;
    let device = std::thread::Builder::new()
        .name("macstream-device".into())
        .spawn(|| (d3d::Device::new(), Instant::now()))
        .context("could not start making the GPU device")?;
    window::enable_dpi_awareness();
    let screen = monitor::primary()?;
    let identity = data.identity()?;
    let wants_sound = data.audio()?.sound;
    eprintln!("Connecting to {} at {}...", host.name, host.address);
    let (session, incoming, has_output) = runtime.block_on(async {
        let connected = macstream_net::client::connect(&identity, &host)
            .await
            .with_context(|| format!("could not connect to {}", host.name))?;
        startup.handshake_ms = startup.at(Instant::now());
        // Finding the speaker takes milliseconds, which listing the decoders outlasts.
        let has_output = wants_sound && sound::has_output();
        if wants_sound && !has_output {
            eprintln!("Windows has no sound output device, so this session has no sound.");
        }
        let (decoders, listed) = codecs_rx.await.context("listing the decoders crashed")??;
        startup.codecs_ms = startup.at(listed);
        anyhow::ensure!(
            !decoders.is_empty(),
            "this PC has no hardware H.264 or HEVC decoder"
        );
        let options = SessionOptions {
            decoders,
            max_width: screen.width,
            max_height: screen.height,
            max_fps: screen.refresh,
            audio: ClientAudio {
                sound: has_output,
                microphone: false,
            },
        };
        let (session, incoming) = connected
            .start(options)
            .await
            .with_context(|| format!("could not start a session with {}", host.name))?;
        anyhow::Ok((session, incoming, has_output))
    })?;
    startup.accepted_ms = startup.at(Instant::now());
    let (device, made) = device
        .join()
        .map_err(|_| anyhow::anyhow!("making the GPU device crashed"))?;
    let device = device?;
    startup.device_ms = startup.at(made);
    // The window thread is single-threaded COM, which clipboard and drag and drop will need.
    start_media(COINIT_APARTMENTTHREADED)?;
    let stream = *session.stream.borrow();
    eprintln!(
        "Connected to {}: {} {}x{} at {} fps.",
        session.host_name,
        stream.codec.name(),
        stream.width,
        stream.height,
        stream.fps
    );
    if has_output && !session.audio.sound {
        eprintln!("{} sends no sound.", session.host_name);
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
            )
        })
        .transpose()?;
    let feed = render::Feed {
        frames: incoming.frames,
        input: session.input.clone(),
        clock: Arc::clone(&session.clock),
        video_bytes: Arc::clone(&session.video_bytes),
        stream,
        startup,
        sound: speaker.as_ref().map(|speaker| speaker.sound().clone()),
    };
    let outcome = window::run(&runtime, &session, device, feed, view);
    drop(speaker);
    session.close();
    runtime.shutdown_timeout(Duration::from_secs(1));
    outcome
}

pub fn decode_test(file: &Path, codec: Codec, size: (u32, u32)) -> Result<()> {
    start_media(COINIT_MULTITHREADED)?;
    for candidate in [Codec::Hevc, Codec::H264] {
        let names: Vec<String> = decoder::find_decoders(candidate)?
            .iter()
            .map(decoder::friendly_name)
            .collect();
        println!(
            "{} decoders: {}",
            candidate.name(),
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        );
    }
    let bytes =
        std::fs::read(file).with_context(|| format!("could not read {}", file.display()))?;
    let units = crate::annexb::access_units(&bytes, codec);
    anyhow::ensure!(
        !units.is_empty(),
        "{} holds no {} pictures",
        file.display(),
        codec.name()
    );

    let device = d3d::Device::new()?;
    let mut decoder = decoder::Decoder::new(&device.device, codec, size)?;
    println!(
        "decoding {} access units with {}",
        units.len(),
        decoder.name
    );
    let mut decoded = 0usize;
    let mut immediate = 0usize;
    let mut last = None;
    let mut slowest = Duration::ZERO;
    let started = Instant::now();
    for (index, unit) in units.iter().enumerate() {
        let before = decoded;
        let call = Instant::now();
        decoder.decode(
            unit.data,
            index as u64 * 16_667,
            unit.keyframe,
            &mut |picture| {
                decoded += 1;
                last = Some(picture);
            },
        )?;
        slowest = slowest.max(call.elapsed());
        if decoded > before {
            immediate += 1;
        }
    }
    let elapsed = started.elapsed();
    let picture = last.context("the decoder produced no pictures")?;
    let size = convert::texture_size(&picture.texture);
    let visible = picture.format.visible;
    println!(
        "decoded {decoded} pictures from {} access units in {:.1} ms",
        units.len(),
        elapsed.as_secs_f64() * 1e3
    );
    println!(
        "{immediate} of {} access units gave a picture straight away",
        units.len()
    );
    println!(
        "mean {:.2} ms, slowest {:.2} ms per access unit",
        elapsed.as_secs_f64() * 1e3 / units.len() as f64,
        slowest.as_secs_f64() * 1e3
    );
    println!(
        "texture {}x{}, visible {}x{} at ({}, {}), full range {}, BT.601 {}",
        size.0,
        size.1,
        visible.right - visible.left,
        visible.bottom - visible.top,
        visible.left,
        visible.top,
        picture.format.full_range,
        picture.format.bt601
    );
    println!(
        "last picture mean luma {:.2}",
        mean_luma(&device, &picture)?
    );

    let (width, height) = (
        (visible.right - visible.left) as u32,
        (visible.bottom - visible.top) as u32,
    );
    let target = render_target(&device, width, height)?;
    let mut converter = convert::Converter::new(&device.device, &device.context)?;
    let view = converter.output_view(&target, (width, height), size)?;
    converter.draw(
        &picture,
        &view,
        (width, height),
        letterbox(width, height, width, height),
    )?;
    let (r, g, b) = mean_rgb(&device, &target, width, height)?;
    println!("last picture after conversion: mean R {r:.2} G {g:.2} B {b:.2}");
    Ok(())
}

fn render_target(device: &d3d::Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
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

fn mean_luma(device: &d3d::Device, picture: &decoder::Picture) -> Result<f64> {
    let visible = picture.format.visible;
    read_back(device, &picture.texture, picture.index, |rows, pitch| {
        let mut sum = 0u64;
        for y in visible.top..visible.bottom {
            let row = &rows[y as usize * pitch..];
            sum += row[visible.left as usize..visible.right as usize]
                .iter()
                .map(|&v| u64::from(v))
                .sum::<u64>();
        }
        sum as f64 / ((visible.right - visible.left) as f64 * (visible.bottom - visible.top) as f64)
    })
}

fn mean_rgb(
    device: &d3d::Device,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<(f64, f64, f64)> {
    read_back(device, texture, 0, |rows, pitch| {
        let mut sums = [0u64; 3];
        for y in 0..height as usize {
            for pixel in rows[y * pitch..y * pitch + width as usize * 4]
                .as_chunks::<4>()
                .0
            {
                sums[0] += u64::from(pixel[2]);
                sums[1] += u64::from(pixel[1]);
                sums[2] += u64::from(pixel[0]);
            }
        }
        let count = f64::from(width) * f64::from(height);
        (
            sums[0] as f64 / count,
            sums[1] as f64 / count,
            sums[2] as f64 / count,
        )
    })
}
