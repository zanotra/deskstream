//! Turning a rendered pointer into what the client draws. Kept apart from the Mac code so it
//! builds and tests on any OS.

use deskstream_proto::control::CursorImage;

/// Converts premultiplied RGBA rows, as Core Graphics renders them, into a [`CursorImage`] with
/// straight alpha. None when every pixel is transparent: apps hide the pointer that way.
pub fn from_premultiplied(
    width: u16,
    height: u16,
    hot: (u16, u16),
    mut rgba: Vec<u8>,
) -> Option<CursorImage> {
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        return None;
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha != 0 && alpha != 255 {
            for channel in &mut pixel[..3] {
                *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some(CursorImage {
        width,
        height,
        hot_x: hot.0.min(width.saturating_sub(1)),
        hot_y: hot.1.min(height.saturating_sub(1)),
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_is_unpremultiplied_and_the_hotspot_kept_inside() {
        let image =
            from_premultiplied(2, 1, (5, 3), vec![64, 0, 128, 128, 10, 20, 30, 255]).unwrap();
        assert_eq!(image.rgba, [128, 0, 255, 128, 10, 20, 30, 255]);
        assert_eq!((image.hot_x, image.hot_y), (1, 0));
        assert!(image.is_valid());
    }

    #[test]
    fn a_transparent_pointer_is_hidden() {
        assert_eq!(from_premultiplied(1, 1, (0, 0), vec![0; 4]), None);
    }
}
