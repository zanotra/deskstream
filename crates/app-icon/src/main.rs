//! Builds the icon in a staged Mac app before it is signed.

use std::{env, fs::File};

use anyhow::{Context, Result};
use icns::{IconElement, IconFamily, IconType::*};

fn main() -> Result<()> {
    let path = env::args_os()
        .nth(1)
        .context("expected an output .icns path")?;
    let mut family = IconFamily::new();
    for kind in [
        RGBA32_16x16,
        RGBA32_16x16_2x,
        RGBA32_32x32,
        RGBA32_32x32_2x,
        RGBA32_128x128,
        RGBA32_128x128_2x,
        RGBA32_256x256,
        RGBA32_256x256_2x,
        RGBA32_512x512,
        RGBA32_512x512_2x,
    ] {
        let png = deskstream_app_icon::mac_tile(kind.pixel_width())?.encode_png()?;
        family.elements.push(IconElement::new(kind.ostype(), png));
    }
    family.write(File::create(&path).with_context(|| format!("could not create {path:?}"))?)?;
    Ok(())
}
