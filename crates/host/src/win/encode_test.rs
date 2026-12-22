//! A check of the encoder without a display or a client: a moving test picture encoded as a
//! session would, from memory instead of the screen.

use super::scale::{Captured, Scaler};
use super::{display, encoder};

/// The moving picture to encode.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Pattern {
    /// Like a desktop: colour bars, a gradient, text-like detail and one moving block.
    Desktop,
    /// Scroll a generated desktop with fine text and a textured image.
    Scroll,
    /// Bars scrolling across a dark background, as the live bench's frame window shows them.
    Bars,
}

/// Exercises the session encoder without capture or display pacing.
pub(crate) fn encode_test(test: crate::cli::EncodeTest) -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use anyhow::{Context, anyhow};
    use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let crate::cli::EncodeTest {
        format,
        out,
        reference,
        width,
        height,
        source,
        pattern,
        fps,
        frames,
        held_percent,
    } = test;
    let size = (width, height);
    let source_size = source.unwrap_or(size);
    anyhow::ensure!(
        [width, height, source_size.0, source_size.1]
            .into_iter()
            .all(|n| (1..=16_384).contains(&n)),
        "expected D3D11 texture dimensions between 1 and 16384"
    );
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
        fps,
        bitrate: crate::sizing::bitrate(size, fps, format),
    };
    let opened = Instant::now();
    let mut encoder = encoder::Encoder::new(&device.device, &config).map_err(fail)?;
    println!(
        "opened {} at {}x{} @ {fps} fps, {} Mb/s, in {} ms",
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
    let mut stream = std::fs::File::create(&out)
        .with_context(|| format!("could not create {}", out.display()))?;
    let mut pictures = reference
        .as_deref()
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
    if matches!(pattern, Pattern::Scroll) {
        test_pattern(&mut bgra, source_size, 0);
        // A repeatable texture in the middle third makes a new strip of detail
        // enter the frame on every scroll, without timing a random number generator.
        let mut noise = 42u32;
        for pixel in bgra
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .skip((source_size.0 * (source_size.1 / 3)) as usize)
            .take((source_size.0 * (source_size.1 / 3)) as usize)
        {
            noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
            for channel in &mut pixel[..3] {
                *channel = *channel / 2 + (noise >> 25) as u8;
            }
        }
    }
    // As a session does: down at once, then up again in small steps. Away from the keyframe in the
    // middle, so another one shows.
    let (cut, climb) = (frames * 5 / 8, frames * 3 / 4);
    let percent_at = |index: u32| match held_percent {
        Some(percent) if index >= climb => {
            (f64::from(percent) * 1.04f64.powf(f64::from((index - climb) / 6))).min(100.0)
        }
        Some(percent) if index >= cut => f64::from(percent),
        _ => 100.0,
    };
    let mut asked = 0;
    for index in 0..frames {
        match pattern {
            Pattern::Desktop => test_pattern(&mut bgra, source_size, index),
            Pattern::Scroll => {
                bgra.rotate_left((source_size.0 as usize * 4) * (17 % source_size.1 as usize))
            }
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
        let bitrate = f64::from(encoder.bitrate) * percent_at(index) / 100.0;
        encoder.set_bitrate(bitrate as u32);
        let started = Instant::now();
        // The first picture and one in the middle are keyframes, as a session's requests make.
        let keyframe = index == 0 || index == frames / 2;
        asked += usize::from(keyframe);
        encoder.encode(&frame, keyframe, &mut write).map_err(fail)?;
        times.push(started.elapsed());
    }
    encoder.finish(&mut write).map_err(fail)?;
    for data in &written {
        stream
            .write_all(data)
            .context("could not write the stream")?;
    }
    times.sort();
    let at = |p: usize| times[(times.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e3;
    println!(
        "{packets} frames from {frames} pictures, {keyframes} keyframes, {} kB; encode median {:.2} ms, slowest {:.2} ms",
        bytes / 1000,
        at(50),
        at(100)
    );
    println!("encode p95 {:.2} ms, p99 {:.2} ms", at(95), at(99));
    anyhow::ensure!(
        packets == frames as usize,
        "NVENC held back or dropped frames"
    );
    if held_percent.is_some() {
        asked += 1;
        for (name, part) in [
            ("before", frames / 2..cut),
            ("held", cut..climb),
            ("climbing", climb..frames),
        ] {
            let pictures = part.len().max(1) as f64;
            let bytes: usize = written[part.start as usize..part.end as usize]
                .iter()
                .map(Vec::len)
                .sum();
            let allowed = part.map(percent_at).sum::<f64>() / pictures / 100.0;
            println!(
                "{name}: {:.1} Mb/s of {:.1}",
                bytes as f64 * 8.0 * f64::from(fps) / pictures / 1e6,
                f64::from(config.bitrate) / 1e6 * allowed
            );
        }
    }
    anyhow::ensure!(
        keyframes == asked,
        "expected {asked} keyframes, got {keyframes}"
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
