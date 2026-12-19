//! Shared pixel artwork for the app bundles, executables and menu bar.

use std::{env, fs::File, path::PathBuf};

use anyhow::{Context, Result};
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};
use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg,
};

const FULL: &[u8] = include_bytes!("../../launcher/ui/icon.svg");
const SMALL: &[u8] = include_bytes!("../../launcher/ui/icon-small.svg");

/// The tile on a transparent square `canvas` pixels wide, `margin` pixels in from each edge.
fn draw(canvas: u32, margin: u32) -> Result<Pixmap> {
    let size = canvas - 2 * margin;
    let svg = if size < 32 { SMALL } else { FULL };
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default())?;
    let scale = size as f32 / tree.size().width();
    let mut pixels = Pixmap::new(canvas, canvas).context("invalid app icon size")?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale).post_translate(margin as f32, margin as f32),
        &mut pixels.as_mut(),
    );
    Ok(pixels)
}

fn tile(size: u32) -> Result<Pixmap> {
    draw(size, 0)
}

/// Mac app icons keep their body within 824 of 1024 px, centred. A whole-pixel margin keeps
/// the tile's edges sharp.
pub fn mac_tile(size: u32) -> Result<Pixmap> {
    draw(size, (size as f32 * 100.0 / 1024.0).round() as u32)
}

fn windows_icons() -> Result<IconDir> {
    let mut icons = IconDir::new(ResourceType::Icon);
    for size in [16, 20, 24, 32, 40, 48, 64, 256] {
        let tile = tile(size)?;
        // tiny-skia stores premultiplied channels, ICO takes straight alpha.
        let rgba = tile
            .pixels()
            .iter()
            .flat_map(|p| {
                let c = p.demultiply();
                [c.red(), c.green(), c.blue(), c.alpha()]
            })
            .collect();
        icons.add_entry(IconDirEntry::encode(&IconImage::from_rgba_data(
            size, size, rgba,
        ))?);
    }
    Ok(icons)
}

/// Embeds the icon and the `name` Windows shows for the app, which otherwise defaults to the
/// package name.
pub fn windows(binary: &str, name: &str) -> Result<()> {
    let path = PathBuf::from(env::var_os("OUT_DIR").context("missing OUT_DIR")?).join("icon.ico");
    windows_icons()?.write(File::create(&path)?)?;
    winresource::WindowsResource::new()
        .set_icon(path.to_str().context("non-Unicode icon path")?)
        .set("FileDescription", name)
        .set("ProductName", "deskstream")
        .compile_for(binary)?;
    Ok(())
}

pub fn menu_template() -> Result<Pixmap> {
    let tree = usvg::Tree::from_data(SMALL, &usvg::Options::default())?;
    let mark = tree
        .node_by_id("mark")
        .context("icon-small.svg has no mark group")?;
    // The template is the foreground alone at 18 points, with one point of padding.
    let mut image = Pixmap::new(36, 36).context("invalid template size")?;
    let scale = 32.0 / mark.abs_stroke_bounding_box().width();
    let transform = Transform::from_scale(scale, scale).post_translate(2.0, 2.0);
    resvg::render_node(mark, transform, &mut image.as_mut()).context("empty menu bar mark")?;
    for pixel in image.data_mut().as_chunks_mut::<4>().0 {
        pixel[..3].fill(0);
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_group_has_all_sizes_with_transparent_corners() -> Result<()> {
        let icons = windows_icons()?;
        let sizes: Vec<_> = icons.entries().iter().map(IconDirEntry::width).collect();
        assert_eq!(sizes, [16, 20, 24, 32, 40, 48, 64, 256]);
        for entry in icons.entries() {
            let image = entry.decode()?;
            assert_eq!(image.width(), image.height());
            assert_eq!(image.rgba_data()[3], 0);
        }
        Ok(())
    }

    #[test]
    fn menu_bar_keeps_the_frames_and_pixel_without_the_tile() -> Result<()> {
        let image = menu_template()?;
        let alpha = |x| image.pixel(x, 18).expect("inside the template").alpha();
        assert_eq!(
            [alpha(4), alpha(10), alpha(18), alpha(25), alpha(31)],
            [255, 0, 255, 0, 255]
        );
        assert!(
            image
                .pixels()
                .iter()
                .all(|p| [p.red(), p.green(), p.blue()] == [0; 3])
        );
        Ok(())
    }
}
