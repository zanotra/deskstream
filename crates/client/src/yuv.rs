//! The arithmetic that turns a decoded picture's Y'CbCr samples into RGB, as one affine matrix a
//! shader applies to the values it samples.

/// Which Y'CbCr matrix the picture was encoded with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

impl Matrix {
    /// The matrix a stream's `matrix_coefficients` code point names (ITU-T H.273). BT.709 stands
    /// for the unspecified and the rare, as HD pictures use it.
    pub fn from_code_point(code: i32) -> Self {
        match code {
            // BT.470BG and SMPTE 170M, both BT.601's matrix.
            5 | 6 => Self::Bt601,
            // BT.2020 with constant luminance is drawn as the non-constant one.
            9 | 10 => Self::Bt2020,
            _ => Self::Bt709,
        }
    }

    /// The luma weights of red and blue.
    fn kr_kb(self) -> (f64, f64) {
        match self {
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 => (0.2126, 0.0722),
            Self::Bt2020 => (0.2627, 0.0593),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bt601 => "BT.601",
            Self::Bt709 => "BT.709",
            Self::Bt2020 => "BT.2020",
        }
    }
}

/// How a picture's samples are stored and what they mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Samples {
    pub matrix: Matrix,
    pub full_range: bool,
    /// 8 or 10.
    pub bits: u32,
    /// Whether 10-bit samples sit in the high bits of 16, so a 16-bit normalized texture reads
    /// them as `code * 64 / 65535`. Otherwise a texture reads `code / (2^bits - 1)`.
    pub high_bits_of_16: bool,
}

/// Rows of R, G and B: each dotted with (Y', Cb, Cr, 1) as sampled, in 0..=1, gives the colour.
pub fn to_rgb(samples: Samples) -> [[f32; 4]; 3] {
    let max = f64::from((1u32 << samples.bits) - 1);
    // A sampled value times this is the sample's code.
    let code = if samples.high_bits_of_16 {
        65535.0 / f64::from(1u32 << (16 - samples.bits))
    } else {
        max
    };
    let step = f64::from(1u32 << (samples.bits - 8));
    // Y' = luma.0 * sampled + luma.1, and the same for each chroma sample, in -0.5..=0.5.
    let (luma, chroma) = if samples.full_range {
        (
            (code / max, 0.0),
            (code / max, -f64::from(1u32 << (samples.bits - 1)) / max),
        )
    } else {
        (
            (code / (219.0 * step), -16.0 / 219.0),
            (code / (224.0 * step), -128.0 / 224.0),
        )
    };
    let (kr, kb) = samples.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    // R = Y' + cr_r Cr, G = Y' + cb_g Cb + cr_g Cr, B = Y' + cb_b Cb.
    let cr_r = 2.0 * (1.0 - kr);
    let cb_b = 2.0 * (1.0 - kb);
    let cb_g = -cb_b * kb / kg;
    let cr_g = -cr_r * kr / kg;
    let row = |cb: f64, cr: f64| {
        [
            luma.0 as f32,
            (cb * chroma.0) as f32,
            (cr * chroma.0) as f32,
            (luma.1 + (cb + cr) * chroma.1) as f32,
        ]
    };
    [row(0.0, cr_r), row(cb_g, cr_g), row(cb_b, 0.0)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(rows: [[f32; 4]; 3], sampled: [f64; 3]) -> [f64; 3] {
        rows.map(|row| {
            f64::from(row[0]) * sampled[0]
                + f64::from(row[1]) * sampled[1]
                + f64::from(row[2]) * sampled[2]
                + f64::from(row[3])
        })
    }

    fn close(actual: [f64; 3], expected: [f64; 3]) {
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 1e-4, "{actual:?} is not {expected:?}");
        }
    }

    const VIDEO_8: Samples = Samples {
        matrix: Matrix::Bt709,
        full_range: false,
        bits: 8,
        high_bits_of_16: false,
    };

    #[test]
    fn video_range_black_and_white_are_exact() {
        let rows = to_rgb(VIDEO_8);
        let eight = |code: f64| code / 255.0;
        close(apply(rows, [16.0, 128.0, 128.0].map(eight)), [0.0; 3]);
        close(apply(rows, [235.0, 128.0, 128.0].map(eight)), [1.0; 3]);
        let ten = Samples {
            bits: 10,
            high_bits_of_16: true,
            ..VIDEO_8
        };
        let high = |code: f64| code * 64.0 / 65535.0;
        let rows = to_rgb(ten);
        close(apply(rows, [64.0, 512.0, 512.0].map(high)), [0.0; 3]);
        close(apply(rows, [940.0, 512.0, 512.0].map(high)), [1.0; 3]);
    }

    #[test]
    fn code_points_name_their_matrix() {
        assert_eq!(Matrix::from_code_point(1), Matrix::Bt709);
        assert_eq!(Matrix::from_code_point(5), Matrix::Bt601);
        assert_eq!(Matrix::from_code_point(6), Matrix::Bt601);
        assert_eq!(Matrix::from_code_point(9), Matrix::Bt2020);
        assert_eq!(Matrix::from_code_point(2), Matrix::Bt709, "unspecified");
    }

    #[test]
    fn full_range_spans_every_code() {
        let full = Samples {
            full_range: true,
            ..VIDEO_8
        };
        let rows = to_rgb(full);
        let eight = |code: f64| code / 255.0;
        close(apply(rows, [0.0, 128.0, 128.0].map(eight)), [0.0, 0.0, 0.0]);
        close(
            apply(rows, [255.0, 128.0, 128.0].map(eight)),
            [1.0, 1.0, 1.0],
        );
    }

    #[test]
    fn primaries_come_back_through_each_matrix() {
        for matrix in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020] {
            let (kr, kb) = matrix.kr_kb();
            // Pure red in full range: Y' = kr, Cb = -kr / 2(1 - kb), Cr = 1/2.
            let y = kr;
            let cb = -kr / (2.0 * (1.0 - kb));
            let cr = 0.5;
            let full = Samples {
                matrix,
                full_range: true,
                ..VIDEO_8
            };
            let sampled = [y, cb + 128.0 / 255.0, cr + 128.0 / 255.0];
            close(apply(to_rgb(full), sampled), [1.0, 0.0, 0.0]);
        }
    }
}
