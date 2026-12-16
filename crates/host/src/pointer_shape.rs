//! Windows pointer shapes, as Desktop Duplication hands them over, turned into the straight-alpha
//! RGBA image the client draws. Kept apart from the Windows code so it builds and tests on any OS.

use macstream_proto::control::{CursorImage, MAX_CURSOR_SIDE};

/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One bit a pixel: an AND mask over an XOR mask, each `height / 2` rows.
    Monochrome,
    /// BGRA with straight alpha.
    Color,
    /// BGRA whose alpha byte says how to combine: 0 replaces the screen, 0xFF XORs it.
    MaskedColor,
}

impl Kind {
    pub fn from_dxgi(kind: u32) -> Option<Self> {
        match kind {
            1 => Some(Self::Monochrome),
            2 => Some(Self::Color),
            4 => Some(Self::MaskedColor),
            _ => None,
        }
    }
}

pub struct Shape<'a> {
    pub kind: Kind,
    /// In pixels; for [`Kind::Monochrome`] the height of both masks together.
    pub width: u32,
    pub height: u32,
    /// Bytes from one row to the next.
    pub pitch: u32,
    pub hot: (u32, u32),
    pub data: &'a [u8],
}

const TRANSPARENT: [u8; 4] = [0, 0, 0, 0];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

/// The pointer as the client draws it, at its own size, or None when it has no visible pixel or
/// does not fit. A pixel that inverts the screen, which a drawn image cannot do, comes out black:
/// that keeps the text I-beam, the usual one, visible on the light backgrounds text sits on.
pub fn to_image(shape: &Shape) -> Option<CursorImage> {
    let rows = match shape.kind {
        Kind::Monochrome => shape.height / 2,
        Kind::Color | Kind::MaskedColor => shape.height,
    };
    let (width, height) = (shape.width as usize, rows as usize);
    let pitch = shape.pitch as usize;
    if width == 0
        || height == 0
        || width > usize::from(MAX_CURSOR_SIDE)
        || height > usize::from(MAX_CURSOR_SIDE)
    {
        return None;
    }
    let needed = match shape.kind {
        Kind::Monochrome => pitch * height * 2,
        Kind::Color | Kind::MaskedColor => pitch * height,
    };
    let min_pitch = match shape.kind {
        Kind::Monochrome => width.div_ceil(8),
        Kind::Color | Kind::MaskedColor => width * 4,
    };
    if pitch < min_pitch || shape.data.len() < needed {
        return None;
    }
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let pixel = match shape.kind {
                Kind::Monochrome => {
                    let bit = |row: usize| shape.data[row * pitch + x / 8] & (0x80 >> (x % 8)) != 0;
                    match (bit(y), bit(y + height)) {
                        (true, false) => TRANSPARENT,
                        (false, false) => BLACK,
                        (false, true) => WHITE,
                        (true, true) => BLACK,
                    }
                }
                Kind::Color => {
                    let at = y * pitch + x * 4;
                    let [b, g, r, a] = [0, 1, 2, 3].map(|i| shape.data[at + i]);
                    [r, g, b, a]
                }
                Kind::MaskedColor => {
                    let at = y * pitch + x * 4;
                    let [b, g, r, mask] = [0, 1, 2, 3].map(|i| shape.data[at + i]);
                    match (mask, [r, g, b]) {
                        (0, _) => [r, g, b, 255],
                        // XOR with black leaves the screen as it is.
                        (_, [0, 0, 0]) => TRANSPARENT,
                        _ => BLACK,
                    }
                }
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
        return None;
    }
    let clamp = |value: u32, side: usize| value.min(side as u32 - 1) as u16;
    Some(CursorImage {
        width: width as u16,
        height: height as u16,
        hot_x: clamp(shape.hot.0, width),
        hot_y: clamp(shape.hot.1, height),
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_masks_become_black_white_and_clear() {
        // 8 pixels wide, 1 row: AND then XOR.
        let data = [0b1100_0000, 0b0110_0000];
        let image = to_image(&Shape {
            kind: Kind::Monochrome,
            width: 4,
            height: 2,
            pitch: 1,
            hot: (9, 0),
            data: &data,
        })
        .unwrap();
        assert!(image.is_valid());
        assert_eq!((image.width, image.height, image.hot_x), (4, 1, 3));
        let pixels: Vec<[u8; 4]> = image.rgba.as_chunks::<4>().0.to_vec();
        assert_eq!(pixels, [TRANSPARENT, BLACK, WHITE, BLACK]);
    }

    #[test]
    fn colour_pointers_swap_to_rgba() {
        let data = [10, 20, 30, 128, 0, 0, 0, 0];
        let image = to_image(&Shape {
            kind: Kind::Color,
            width: 2,
            height: 1,
            pitch: 8,
            hot: (0, 0),
            data: &data,
        })
        .unwrap();
        assert_eq!(image.rgba, [30, 20, 10, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn masked_colour_replaces_or_inverts() {
        let data = [10, 20, 30, 0, 0, 0, 0, 0xff, 255, 255, 255, 0xff];
        let image = to_image(&Shape {
            kind: Kind::MaskedColor,
            width: 3,
            height: 1,
            pitch: 12,
            hot: (0, 0),
            data: &data,
        })
        .unwrap();
        assert_eq!(image.rgba, [30, 20, 10, 255, 0, 0, 0, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn invisible_short_or_huge_shapes_give_nothing() {
        let clear = [0u8; 8];
        let shape = |kind, width, height, pitch, data| Shape {
            kind,
            width,
            height,
            pitch,
            hot: (0, 0),
            data,
        };
        assert_eq!(to_image(&shape(Kind::Color, 2, 1, 8, &clear)), None);
        assert_eq!(to_image(&shape(Kind::Color, 4, 1, 16, &clear)), None);
        assert_eq!(to_image(&shape(Kind::Color, 1, 1, 2, &clear)), None);
        let huge = vec![255u8; 300 * 4];
        assert_eq!(to_image(&shape(Kind::Color, 300, 1, 1200, &huge)), None);
        assert_eq!(Kind::from_dxgi(3), None);
    }
}
