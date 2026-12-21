//! The decode-test command, the same on every platform: decodes a file as a session would, times
//! the decoder alone, and with a reference measures how closely the pictures the window would
//! show match their source.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskstream_proto::control::Codec;

use crate::annexb::AccessUnit;
use crate::fidelity::{Fidelity, mean_rgb};

/// A platform's decoder, and its converter drawing as the window would.
pub trait TestDecoder {
    type Picture;

    /// Decodes one access unit and returns the pictures it gave.
    fn decode(&mut self, unit: &AccessUnit) -> Result<Vec<Self::Picture>>;
    /// Draws `picture` as the window would and reads it back: its size, and tightly packed RGBA.
    fn to_rgba(&mut self, picture: &Self::Picture) -> Result<((u32, u32), Vec<u8>)>;
    /// What holds the picture, such as "NV12 (8-bit 4:2:0) textures".
    fn storage(&self, picture: &Self::Picture) -> String;
    /// Its range and matrix, such as "video range, BT.709".
    fn colour(&self, picture: &Self::Picture) -> String;
    /// The most bytes an access unit may have at `size`, when the decoder says.
    fn frame_limit(&self, size: (u32, u32)) -> Option<u32>;
}

pub fn run(
    decoder: &mut impl TestDecoder,
    file: &Path,
    codec: Codec,
    reference: Option<&Path>,
) -> Result<()> {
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

    let mut fidelity = Fidelity::default();
    let mut decoded = 0usize;
    let mut immediate = 0usize;
    let mut times = Vec::with_capacity(units.len());
    let mut decoding = Duration::ZERO;
    let mut last_rgba = Vec::new();
    let mut last = None;
    // Each storage in the order they came: a stream can switch at a keyframe.
    let mut storages: Vec<String> = Vec::new();
    for unit in &units {
        let call = Instant::now();
        let pictures = decoder.decode(unit)?;
        let took = call.elapsed();
        decoding += took;
        times.push(took);
        if !pictures.is_empty() {
            immediate += 1;
        }
        // Converted and read back outside the timing, which is the decoder's alone.
        for picture in pictures {
            let (size, rgba) = decoder.to_rgba(&picture)?;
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
            let storage = decoder.storage(&picture);
            if storages.last() != Some(&storage) {
                storages.push(storage);
            }
            last = Some((decoder.colour(&picture), size));
            last_rgba = rgba;
            decoded += 1;
        }
    }
    let (colour, size) = last.context("the decoder produced no pictures")?;
    println!(
        "decoded {decoded} pictures from {} access units in {:.1} ms",
        units.len(),
        decoding.as_secs_f64() * 1e3
    );
    println!(
        "{immediate} of {} access units gave a picture straight away",
        units.len()
    );
    times.sort_unstable();
    let at = |p: usize| times[(times.len() * p).div_ceil(100) - 1].as_secs_f64() * 1e3;
    println!(
        "decode median {:.2} ms, p95 {:.2} ms, p99 {:.2} ms",
        at(50),
        at(95),
        at(99)
    );
    println!(
        "mean {:.2} ms, slowest {:.2} ms per access unit",
        decoding.as_secs_f64() * 1e3 / units.len() as f64,
        at(100)
    );
    println!(
        "pictures {}x{} in {}, {colour}",
        size.0,
        size.1,
        storages.join(", then ")
    );
    let largest = units.iter().map(|unit| unit.data.len()).max().unwrap_or(0);
    match decoder.frame_limit(size) {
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
