//! Resizing a pointer image, which a host does when it streams its screen at another size and a
//! client does to match the pointer to the video's size in its window.

use crate::control::{CursorImage, MAX_CURSOR_SIDE};

impl CursorImage {
    /// This image scaled by `factor`, at most [`MAX_CURSOR_SIDE`] on each side. Filtering works on
    /// premultiplied colour, so transparent pixels never bleed dark edges into the outline.
    pub fn scaled(&self, factor: f64) -> CursorImage {
        let side = |pixels: u16| {
            ((f64::from(pixels) * factor).round() as u32).clamp(1, u32::from(MAX_CURSOR_SIDE))
        };
        let (width, height) = (side(self.width), side(self.height));
        let (source_width, source_height) = (usize::from(self.width), usize::from(self.height));
        let premultiplied: Vec<[f64; 4]> = self
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| {
                let alpha = f64::from(pixel[3]) / 255.0;
                [
                    f64::from(pixel[0]) * alpha,
                    f64::from(pixel[1]) * alpha,
                    f64::from(pixel[2]) * alpha,
                    f64::from(pixel[3]),
                ]
            })
            .collect();
        let at = |x: usize, y: usize| premultiplied[y * source_width + x];

        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for row in 0..height {
            // Sample at pixel centres, clamped to the image.
            let y = ((f64::from(row) + 0.5) * f64::from(self.height) / f64::from(height) - 0.5)
                .clamp(0.0, (source_height - 1) as f64);
            let (y0, fy) = (y.floor() as usize, y.fract());
            let y1 = (y0 + 1).min(source_height - 1);
            for column in 0..width {
                let x = ((f64::from(column) + 0.5) * f64::from(self.width) / f64::from(width)
                    - 0.5)
                    .clamp(0.0, (source_width - 1) as f64);
                let (x0, fx) = (x.floor() as usize, x.fract());
                let x1 = (x0 + 1).min(source_width - 1);
                let mut pixel = [0.0; 4];
                for (channel, value) in pixel.iter_mut().enumerate() {
                    let top = at(x0, y0)[channel] * (1.0 - fx) + at(x1, y0)[channel] * fx;
                    let bottom = at(x0, y1)[channel] * (1.0 - fx) + at(x1, y1)[channel] * fx;
                    *value = top * (1.0 - fy) + bottom * fy;
                }
                let alpha = pixel[3];
                let straight = |value: f64| {
                    if alpha <= 0.0 {
                        0
                    } else {
                        (value * 255.0 / alpha).round().clamp(0.0, 255.0) as u8
                    }
                };
                rgba.extend_from_slice(&[
                    straight(pixel[0]),
                    straight(pixel[1]),
                    straight(pixel[2]),
                    alpha.round().clamp(0.0, 255.0) as u8,
                ]);
            }
        }
        // Scale the hotspot by the size actually reached, which the cap may have held back.
        let hot = |hot: u16, side: u32, source: u16| {
            ((f64::from(hot) * f64::from(side) / f64::from(source)).round() as u32).min(side - 1)
                as u16
        };
        CursorImage {
            width: width as u16,
            height: height as u16,
            hot_x: hot(self.hot_x, width, self.width),
            hot_y: hot(self.hot_y, height, self.height),
            rgba,
        }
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
    fn an_unscaled_pointer_keeps_its_pixels_and_clears_hidden_colour() {
        let mut expected = image();
        // Colour under zero alpha carries nothing and comes back as zero.
        expected.rgba[4..8].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(image().scaled(1.0), expected);
    }

    #[test]
    fn scaling_keeps_colour_off_transparent_pixels_and_moves_the_hotspot() {
        let scaled = image().scaled(2.0);
        assert_eq!(
            (scaled.width, scaled.height, scaled.hot_x, scaled.hot_y),
            (4, 4, 2, 2)
        );
        assert!(scaled.is_valid());
        // Between red and the transparent blue the colour stays red; only alpha fades.
        let pixel = &scaled.rgba[4..8];
        assert_eq!(&pixel[..3], &[255, 0, 0]);
        assert!(pixel[3] > 0 && pixel[3] < 255);
    }

    #[test]
    fn huge_pointers_are_capped_with_the_hotspot_in_proportion() {
        let scaled = image().scaled(1000.0);
        assert_eq!(
            (scaled.width, scaled.hot_x),
            (MAX_CURSOR_SIDE, MAX_CURSOR_SIDE / 2)
        );
    }
}
