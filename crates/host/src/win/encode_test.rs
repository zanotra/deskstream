//! A check of the encoder without a display or a client: a moving test picture encoded as a
//! session would, from memory instead of the screen.

use super::scale::{Captured, Scaler};
use super::{display, encoder};

/// The moving picture to encode.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Pattern {
    /// Like a desktop: colour bars, a gradient, text-like detail and one moving block.
    Desktop,
    /// Bars scrolling across a dark background, as the live bench's frame window shows them.
    Bars,
}

/// Encodes `frames` pictures of a moving `pattern` made at `source` size into a stream of
/// `size` in `format`, as a session would but from memory instead of the display, and writes the
/// stream to `out` and the pictures, as RGBA, to `reference`. Prints what it made and how long
/// NVENC took.
pub fn encode_test(
    format: deskstream_proto::control::VideoFormat,
    pattern: Pattern,
    source_size: (u32, u32),
    size: (u32, u32),
    frames: u32,
    out: &std::path::Path,
    reference: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use anyhow::{Context, anyhow};
    use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let fail = |error: String| anyhow!(error);
    anyhow::ensure!(
        reference.is_none() || source_size == size,
        "a reference needs the pictures at the stream's size, so no scaling"
    );
    let adapter = display::largest_adapter().map_err(fail)?;
    let device = display::Device::new(&adapter).map_err(fail)?;
    let config = encoder::Config {
        format,
        width: size.0,
        height: size.1,
        fps: 60,
        bitrate: crate::sizing::bitrate(size, 60, format),
    };
    let opened = Instant::now();
    let mut encoder = encoder::Encoder::new(&device.device, &config).map_err(fail)?;
    println!(
        "opened {} at {}x{}, {} Mb/s, in {} ms",
        format.name(),
        size.0,
        size.1,
        config.bitrate / 1_000_000,
        opened.elapsed().as_millis()
    );
    let desc = D3D11_TEXTURE2D_DESC {
        Width: source_size.0,
        Height: source_size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        ..Default::default()
    };
    let mut source = None;
    // SAFETY: a plain texture description on a live device.
    unsafe {
        device
            .device
            .CreateTexture2D(&desc, None, Some(&mut source))
    }
    .context("could not make the source texture")?;
    let source = source.context("D3D11 returned no texture")?;
    let mut stream = std::fs::File::create(out)
        .with_context(|| format!("could not create {}", out.display()))?;
    let mut pictures = reference
        .map(|path| {
            std::fs::File::create(path)
                .with_context(|| format!("could not create {}", path.display()))
        })
        .transpose()?;
    let (mut bytes, mut keyframes, mut packets) = (0usize, 0usize, 0usize);
    let mut times: Vec<Duration> = Vec::new();
    let mut bgra = vec![0u8; source_size.0 as usize * source_size.1 as usize * 4];
    let mut scaler = Scaler::new(size.0, size.1);
    let mut written = Vec::new();
    let mut write = |packet: encoder::Packet| {
        bytes += packet.data.len();
        keyframes += usize::from(packet.keyframe);
        packets += 1;
        written.push(packet.data);
    };
    for index in 0..frames {
        match pattern {
            Pattern::Desktop => test_pattern(&mut bgra, source_size, index),
            Pattern::Bars => bars(&mut bgra, source_size, index),
        }
        if let Some(pictures) = &mut pictures {
            let rgba: Vec<u8> = bgra
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|[b, g, r, a]| [*r, *g, *b, *a])
                .collect();
            pictures
                .write_all(&rgba)
                .context("could not write the reference")?;
        }
        // SAFETY: the data covers the whole texture at its row pitch.
        unsafe {
            device.context.UpdateSubresource(
                &source,
                0,
                None,
                bgra.as_ptr().cast(),
                source_size.0 * 4,
                0,
            );
        }
        // As capture does with each desktop picture.
        let frame = match scaler
            .capture(&device, &source, None, || encoder.frame())
            .map_err(fail)?
        {
            Captured::Ready(frame) => frame,
            Captured::NeedsScale => {
                let frame = encoder.frame().map_err(fail)?;
                scaler.finish(&frame).map_err(fail)?;
                frame
            }
        };
        let started = Instant::now();
        // The first picture and one in the middle are keyframes, as a session's requests make.
        encoder
            .encode(&frame, index == 0 || index == frames / 2, &mut write)
            .map_err(fail)?;
        times.push(started.elapsed());
    }
    encoder.finish(&mut write).map_err(fail)?;
    for data in &written {
        stream
            .write_all(data)
            .context("could not write the stream")?;
    }
    times.sort();
    let median = times.get(times.len() / 2).copied().unwrap_or_default();
    let slowest = times.last().copied().unwrap_or_default();
    println!(
        "{packets} frames from {frames} pictures, {keyframes} keyframes, {} kB; encode median {:.2} ms, slowest {:.2} ms",
        bytes / 1000,
        median.as_secs_f64() * 1000.0,
        slowest.as_secs_f64() * 1000.0
    );
    anyhow::ensure!(
        packets == frames as usize,
        "NVENC held back or dropped frames"
    );
    Ok(())
}

/// Bars 160 pixels wide every 320 on a dark background, as the live bench's frame window draws
/// them: 240 pixels a second at each tick of its 64 Hz timer, so 3 or 4 whole pixels a picture.
fn bars(bgra: &mut [u8], size: (u32, u32), index: u32) {
    const BACKGROUND: [u8; 3] = [40, 40, 48];
    const BARS: [[u8; 3]; 4] = [
        [70, 110, 160],
        [80, 140, 100],
        [150, 120, 70],
        [120, 90, 140],
    ];
    let width = size.0 as usize;
    let offset = (index as usize * 15 + 2) / 4 % 1280;
    for (x, column) in (0..width).map(|x| (x, (x + 1280 - offset) % 1280)) {
        let [r, g, b] = if column % 320 < 160 {
            BARS[column / 320]
        } else {
            BACKGROUND
        };
        for row in bgra.chunks_exact_mut(width * 4) {
            row[x * 4..x * 4 + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
}

/// A picture like a desktop's: flat colour bars, a smooth gradient, dark text-like detail on
/// white, and one block that moves `index` steps across, so most of it stays still between frames.
fn test_pattern(bgra: &mut [u8], size: (u32, u32), index: u32) {
    const BARS: [[u8; 3]; 8] = [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [0, 255, 255],
        [255, 0, 255],
        [255, 255, 0],
        [255, 255, 255],
        [128, 128, 128],
    ];
    let (width, height) = (size.0 as usize, size.1 as usize);
    let block = (
        index as usize * 8 % width.max(1),
        (height / 3).saturating_sub(64),
    );
    for y in 0..height {
        for x in 0..width {
            let in_block =
                (block.0..block.0 + 128).contains(&x) && (block.1..block.1 + 128).contains(&y);
            let [r, g, b] = if in_block {
                [255, 140, 0]
            } else if y < height / 3 {
                BARS[x * BARS.len() / width.max(1)]
            } else if y < height * 2 / 3 {
                [
                    (x * 255 / width.max(1)) as u8,
                    ((y - height / 3) * 255 / (height / 3).max(1)) as u8,
                    64,
                ]
            } else {
                // Glyph-sized cells of strokes, on white.
                let ink = (x / 2) % 5 < 3 && (y / 2) % 8 < 5 && (x / 10 + y / 16) % 3 != 0;
                if ink { [20, 20, 30] } else { [255, 255, 255] }
            };
            let at = (y * width + x) * 4;
            bgra[at..at + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
}
