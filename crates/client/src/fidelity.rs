//! How closely decoded pictures match their source, per channel, so a test can show what chroma
//! subsampling costs: 4:2:0 blurs the colour of fine text, which shows in Cb and Cr far more than
//! in luma.

use std::fmt;

/// Squared errors between source and decoded RGBA pictures, summed over every picture added.
#[derive(Debug, Default)]
pub struct Fidelity {
    /// Luma, Cb, Cr (BT.709, on the 0 to 255 scale) and the three RGB channels together.
    squared: [f64; 4],
    pixels: u64,
    pictures: u32,
}

/// Peak signal-to-noise ratios in dB; infinite where the pictures match exactly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Psnr {
    pub luma: f64,
    pub cb: f64,
    pub cr: f64,
    pub rgb: f64,
}

/// BT.709 luma and colour differences of an RGB pixel, all on the 0 to 255 scale.
fn ycbcr(pixel: &[u8]) -> [f64; 3] {
    const KR: f64 = 0.2126;
    const KB: f64 = 0.0722;
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(f64::from);
    let y = KR * r + (1.0 - KR - KB) * g + KB * b;
    [
        y,
        (b - y) / (2.0 * (1.0 - KB)),
        (r - y) / (2.0 * (1.0 - KR)),
    ]
}

fn psnr(squared: f64, samples: f64) -> f64 {
    if squared == 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0 * 255.0 / (squared / samples)).log10()
}

impl Fidelity {
    /// Adds one picture and its source, both RGBA with the same size; the alpha is ignored.
    pub fn add(&mut self, source: &[u8], decoded: &[u8]) {
        assert_eq!(source.len(), decoded.len(), "pictures of different sizes");
        for (from, to) in source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(decoded.as_chunks::<4>().0)
        {
            let (a, b) = (ycbcr(from), ycbcr(to));
            for channel in 0..3 {
                self.squared[channel] += (a[channel] - b[channel]).powi(2);
                let rgb = f64::from(from[channel]) - f64::from(to[channel]);
                self.squared[3] += rgb * rgb;
            }
        }
        self.pixels += source.len() as u64 / 4;
        self.pictures += 1;
    }

    pub fn pictures(&self) -> u32 {
        self.pictures
    }

    pub fn psnr(&self) -> Psnr {
        let pixels = self.pixels as f64;
        Psnr {
            luma: psnr(self.squared[0], pixels),
            cb: psnr(self.squared[1], pixels),
            cr: psnr(self.squared[2], pixels),
            rgb: psnr(self.squared[3], pixels * 3.0),
        }
    }
}

impl fmt::Display for Fidelity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Psnr { luma, cb, cr, rgb } = self.psnr();
        write!(
            f,
            "PSNR over {} pictures: Y {luma:.2} dB, Cb {cb:.2} dB, Cr {cr:.2} dB, RGB {rgb:.2} dB",
            self.pictures
        )
    }
}

/// The mean of each RGB channel of an RGBA picture.
pub fn mean_rgb(rgba: &[u8]) -> [f64; 3] {
    let mut sums = [0u64; 3];
    for pixel in rgba.as_chunks::<4>().0 {
        for channel in 0..3 {
            sums[channel] += u64::from(pixel[channel]);
        }
    }
    let count = (rgba.len() / 4).max(1) as f64;
    sums.map(|sum| sum as f64 / count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Red text on a blue background, a pixel wide, as small text looks.
    fn stripes(width: usize, height: usize) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                if i % 2 == 0 {
                    [220, 30, 40, 255]
                } else {
                    [20, 40, 200, 255]
                }
            })
            .collect()
    }

    /// What 4:2:0 does to colour: each 2x2 block shares one Cb and Cr, the average of the four.
    fn subsampled(rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut out = rgba.to_vec();
        for by in (0..height).step_by(2) {
            for bx in (0..width).step_by(2) {
                let at = |x: usize, y: usize| ((by + y) * width + bx + x) * 4;
                let block = [at(0, 0), at(1, 0), at(0, 1), at(1, 1)];
                let mean = block.iter().fold([0.0; 3], |sum, &i| {
                    let c = ycbcr(&rgba[i..i + 4]);
                    [sum[0], sum[1] + c[1] / 4.0, sum[2] + c[2] / 4.0]
                });
                for &i in &block {
                    let y = ycbcr(&rgba[i..i + 4])[0];
                    let r = y + 2.0 * (1.0 - 0.2126) * mean[2];
                    let b = y + 2.0 * (1.0 - 0.0722) * mean[1];
                    let g = (y - 0.2126 * r - 0.0722 * b) / (1.0 - 0.2126 - 0.0722);
                    for (channel, value) in [r, g, b].into_iter().enumerate() {
                        out[i + channel] = value.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        out
    }

    #[test]
    fn identical_pictures_are_lossless() {
        let picture = stripes(8, 4);
        let mut fidelity = Fidelity::default();
        fidelity.add(&picture, &picture);
        let psnr = fidelity.psnr();
        assert!(psnr.luma.is_infinite() && psnr.cb.is_infinite() && psnr.rgb.is_infinite());
        assert_eq!(fidelity.pictures(), 1);
    }

    #[test]
    fn one_level_off_everywhere_is_48_db() {
        let picture = stripes(8, 4);
        let off: Vec<u8> = picture.iter().map(|&v| v.saturating_add(1)).collect();
        let mut fidelity = Fidelity::default();
        fidelity.add(&picture, &off);
        let psnr = fidelity.psnr();
        // 20 log10(255) for an error of exactly one, which a grey shift leaves in luma only.
        assert!((psnr.rgb - 48.13).abs() < 0.01, "{psnr:?}");
        assert!((psnr.luma - 48.13).abs() < 0.01, "{psnr:?}");
        assert!(psnr.cb > 80.0 && psnr.cr > 80.0, "{psnr:?}");
    }

    #[test]
    fn subsampling_shows_in_chroma_not_luma() {
        let (width, height) = (16, 8);
        let picture = stripes(width, height);
        let mut fidelity = Fidelity::default();
        fidelity.add(&picture, &subsampled(&picture, width, height));
        let psnr = fidelity.psnr();
        assert!(psnr.luma > 45.0, "{psnr:?}");
        assert!(psnr.cb < 20.0 && psnr.cr < 20.0, "{psnr:?}");
    }

    #[test]
    fn mean_rgb_ignores_alpha() {
        assert_eq!(
            mean_rgb(&[10, 20, 30, 0, 30, 40, 50, 255]),
            [20.0, 30.0, 40.0]
        );
    }
}
