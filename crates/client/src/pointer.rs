//! Sizing the host's pointer for the window, so it matches the pointer's size in the video at
//! whatever size the video is shown.

use deskstream_proto::control::CursorImage;

/// A pointer ready for Windows: blue, green, red and straight alpha per pixel, rows from the top.
#[derive(Debug, PartialEq, Eq)]
pub struct Scaled {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub bgra: Vec<u8>,
}

/// Scales `image` by `factor`, the window's pixels per video pixel, at most
/// [`deskstream_proto::control::MAX_CURSOR_SIDE`] a side, the largest Windows draws reliably.
pub fn scale(image: &CursorImage, factor: f64) -> Scaled {
    let scaled = image.scaled(factor);
    let mut bgra = scaled.rgba;
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Scaled {
        width: u32::from(scaled.width),
        height: u32::from(scaled.height),
        hot_x: u32::from(scaled.hot_x),
        hot_y: u32::from(scaled.hot_y),
        bgra,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> CursorImage {
        CursorImage {
            width: 2,
            height: 2,
            hot_x: 1,
            hot_y: 1,
            rgba: vec![
                255, 0, 0, 255, // red
                0, 0, 255, 0, // transparent blue
                0, 255, 0, 255, // green
                0, 0, 0, 128, // half-transparent black
            ],
        }
    }

    #[test]
    fn unscaled_pointers_only_swap_to_bgra() {
        let scaled = scale(&image(), 1.0);
        assert_eq!(
            (scaled.width, scaled.height, scaled.hot_x, scaled.hot_y),
            (2, 2, 1, 1)
        );
        assert_eq!(
            scaled.bgra,
            [0, 0, 255, 255, 0, 0, 0, 0, 0, 255, 0, 255, 0, 0, 0, 128]
        );
    }
}
