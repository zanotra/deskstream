//! Images as they travel, PNG, and as the Windows clipboard holds them, device-independent
//! bitmaps. Sizes are checked before pixels are allocated, so a small header cannot ask for
//! gigabytes.

use std::io::{Cursor, Write};

use deskstream_proto::share::MAX_CLIPBOARD_BYTES;

/// The most pixels a side may have to be converted.
pub const MAX_SIDE: u32 = 16384;
/// The most pixels an image may have to be converted: 256 MiB as RGBA.
pub const MAX_PIXELS: u64 = 64 << 20;

/// A PNG to send that is larger than this is encoded again for size. Half the limit on a copy
/// leaves the text beside the image as much room.
const LARGE_PNG: usize = MAX_CLIPBOARD_BYTES / 2;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const V5_SIZE: u32 = 124;
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;

/// Why an image an app copied is left out of the copy sent.
#[derive(Debug, PartialEq, Eq)]
pub enum LeftOut {
    /// Larger than [`fits`] allows.
    TooLarge,
    /// In a form this does not read.
    Unreadable,
}

/// The image to send, or None; `too_large` is set when it was left out for its size, so a copy
/// left with nothing is reported as too large rather than ignored.
pub fn sent(image: Result<Vec<u8>, LeftOut>, too_large: &mut bool) -> Option<Vec<u8>> {
    match image {
        Ok(png) => Some(png),
        Err(LeftOut::TooLarge) => {
            *too_large = true;
            None
        }
        Err(LeftOut::Unreadable) => {
            tracing::info!("an image on the clipboard did not read; it is not shared");
            None
        }
    }
}

/// A PNG an app copied, as it is, once its header gives a size an image may have. The receiver
/// decodes it fully.
pub fn checked_png(png: Vec<u8>) -> Result<Vec<u8>, LeftOut> {
    let mut decoder = png::Decoder::new(Cursor::new(&png));
    let info = decoder
        .read_header_info()
        .map_err(|_| LeftOut::Unreadable)?;
    if !fits(info.width, info.height) {
        return Err(LeftOut::TooLarge);
    }
    drop(decoder);
    Ok(png)
}

/// A bitmap an app copied, as the PNG to send.
pub fn png_from_dib(dib: &[u8]) -> Result<Vec<u8>, LeftOut> {
    match Image::from_dib(dib) {
        Some(image) => image.png_to_send(LARGE_PNG).ok_or(LeftOut::Unreadable),
        None => {
            let size = i32_at(dib, 4)
                .and_then(|width| u32::try_from(width).ok())
                .zip(i32_at(dib, 8).map(i32::unsigned_abs));
            match size {
                Some((width, height)) if !fits(width, height) => Err(LeftOut::TooLarge),
                _ => Err(LeftOut::Unreadable),
            }
        }
    }
}

/// An image as 8-bit RGBA, top row first.
#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Whether an image of this size may be converted.
pub fn fits(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SIDE
        && height <= MAX_SIDE
        && u64::from(width) * u64::from(height) <= MAX_PIXELS
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn i32_at(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Where an 8-bit channel sits in a 32-bit pixel, from its mask; None unless the mask is 8
/// contiguous bits.
fn shift(mask: u32) -> Option<u32> {
    let shift = mask.trailing_zeros();
    (mask != 0 && mask >> shift == 0xFF).then_some(shift)
}

impl Image {
    /// A device-independent bitmap, as CF_DIB and CF_DIBV5 hold it. Only uncompressed 24- and
    /// 32-bit bitmaps, which is what screenshots and browsers put on the clipboard.
    pub(crate) fn from_dib(dib: &[u8]) -> Option<Self> {
        let header = u32_at(dib, 0)? as usize;
        if header < 40 {
            return None;
        }
        let width = u32::try_from(i32_at(dib, 4)?).ok()?;
        let signed_height = i32_at(dib, 8)?;
        let height = signed_height.unsigned_abs();
        let bits = u16_at(dib, 14)?;
        let compression = u32_at(dib, 16)?;
        let colors_used = u32_at(dib, 32)? as usize;
        if !fits(width, height) {
            return None;
        }
        // The channel masks, red, green, blue and alpha, and where the pixels start.
        let (masks, start) = match (compression, bits) {
            (BI_RGB, 24) => (None, header),
            (BI_RGB, 32) => (Some([0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0]), header),
            // A version 4 or 5 header holds its masks; a plain one is followed by three.
            (BI_BITFIELDS, 32) if header >= 56 => {
                let masks = [
                    u32_at(dib, 40)?,
                    u32_at(dib, 44)?,
                    u32_at(dib, 48)?,
                    u32_at(dib, 52)?,
                ];
                // The CF_DIBV5 Windows makes from an app's bitmap repeats them after the header.
                let repeated = (0..3).all(|at| u32_at(dib, header + at * 4) == Some(masks[at]));
                (Some(masks), if repeated { header + 12 } else { header })
            }
            (BI_BITFIELDS, 32) => (
                Some([
                    u32_at(dib, header)?,
                    u32_at(dib, header + 4)?,
                    u32_at(dib, header + 8)?,
                    0,
                ]),
                header + 12,
            ),
            _ => return None,
        };
        // Bitmaps of more than 8 bits may still carry a color table, which nothing here uses.
        let start = start.checked_add(colors_used.checked_mul(4)?)?;
        let (width, height) = (width as usize, height as usize);
        let stride = (width * usize::from(bits)).div_ceil(32) * 4;
        let pixels = dib.get(start..start.checked_add(stride.checked_mul(height)?)?)?;
        let mut rgba = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            // Bottom-up unless the height is negative.
            let source = if signed_height < 0 {
                row
            } else {
                height - 1 - row
            };
            let line = &pixels[source * stride..][..stride];
            match masks {
                None => {
                    for pixel in &line.as_chunks::<3>().0[..width] {
                        rgba.extend([pixel[2], pixel[1], pixel[0], 255]);
                    }
                }
                Some([red, green, blue, alpha]) => {
                    let (red, green, blue) = (shift(red)?, shift(green)?, shift(blue)?);
                    let alpha = shift(alpha);
                    for pixel in &line.as_chunks::<4>().0[..width] {
                        let value = u32::from_le_bytes(*pixel);
                        let channel = |shift: u32| (value >> shift) as u8;
                        rgba.extend([
                            channel(red),
                            channel(green),
                            channel(blue),
                            alpha.map_or(255, channel),
                        ]);
                    }
                }
            }
        }
        // Many apps leave the fourth byte of a 32-bit pixel at 0 without meaning transparency.
        if rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0) {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        Some(Self {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    }

    /// The other machine's PNG, decoded and encoded again before it reaches the clipboard, so the
    /// system's image decoders and other apps read only what this crate wrote. Returns the image
    /// and its new PNG.
    pub fn received(png: &[u8]) -> Result<(Self, Vec<u8>), &'static str> {
        let image = Self::from_png(png).ok_or("the copied image did not decode")?;
        let png = image.png().ok_or("the copied image did not encode")?;
        Ok((image, png))
    }

    /// A PNG of any color type and depth.
    pub fn from_png(png: &[u8]) -> Option<Self> {
        let mut decoder = png::Decoder::new(Cursor::new(png));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let (width, height) = (reader.info().width, reader.info().height);
        if !fits(width, height) {
            return None;
        }
        let mut buffer = vec![0; reader.output_buffer_size()?];
        let frame = reader.next_frame(&mut buffer).ok()?;
        let channels = match frame.color_type {
            png::ColorType::Grayscale => 1,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => {
                buffer.truncate(frame.buffer_size());
                return Some(Self {
                    width: frame.width,
                    height: frame.height,
                    rgba: buffer,
                });
            }
            png::ColorType::Indexed => return None,
        };
        // An animated PNG's first frame can be smaller than the image.
        let (width, height) = (frame.width, frame.height);
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for line in buffer[..frame.buffer_size()].chunks_exact(frame.line_size) {
            for pixel in line
                .get(..width as usize * channels)?
                .chunks_exact(channels)
            {
                rgba.extend(match *pixel {
                    [gray] => [gray, gray, gray, 255],
                    [gray, alpha] => [gray, gray, gray, alpha],
                    [red, green, blue] => [red, green, blue, 255],
                    _ => return None,
                });
            }
        }
        Some(Self {
            width,
            height,
            rgba,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// As PNG, without the alpha channel when every pixel is opaque.
    pub fn png(&self) -> Option<Vec<u8>> {
        // Screenshots are large and copies should go at once; the bytes count less on a LAN.
        self.encoded(png::Compression::Fastest)
    }

    /// As [`Image::png`], or slower and smaller when that takes more than `large` bytes, so an
    /// image near the limit on a copy still goes.
    fn png_to_send(&self, large: usize) -> Option<Vec<u8>> {
        let quick = self.png()?;
        if quick.len() <= large {
            return Some(quick);
        }
        let small = self.encoded(png::Compression::Fast)?;
        Some(if small.len() < quick.len() {
            small
        } else {
            quick
        })
    }

    fn encoded(&self, compression: png::Compression) -> Option<Vec<u8>> {
        let pixels = self.rgba.as_chunks::<4>().0;
        let opaque = pixels.iter().all(|pixel| pixel[3] == 255);
        let color = if opaque {
            png::ColorType::Rgb
        } else {
            png::ColorType::Rgba
        };
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        let mut writer = encoder.write_header().ok()?;
        if opaque {
            let mut stream = writer.stream_writer().ok()?;
            let mut row = Vec::with_capacity(self.width as usize * 3);
            for line in pixels.chunks_exact(self.width as usize) {
                row.clear();
                row.extend(line.iter().flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]));
                stream.write_all(&row).ok()?;
            }
            stream.finish().ok()?;
        } else {
            writer.write_image_data(&self.rgba).ok()?;
        }
        writer.finish().ok()?;
        Some(out)
    }

    /// As a CF_DIBV5: 32-bit, bottom-up, with straight alpha, which Windows also offers as CF_DIB
    /// to apps that ask for that.
    pub fn dibv5(&self) -> Vec<u8> {
        let (width, height) = (self.width, self.height);
        let mut dib = Vec::with_capacity(V5_SIZE as usize + self.rgba.len());
        let mut put = |value: u32| dib.extend(value.to_le_bytes());
        put(V5_SIZE);
        put(width);
        // Positive: bottom-up, which every reader takes.
        put(height);
        put(1 | (32 << 16)); // planes, then bits per pixel
        put(BI_BITFIELDS);
        put(width * height * 4);
        put(0); // horizontal resolution
        put(0); // vertical resolution
        put(0); // colors used
        put(0); // colors important
        put(0x00FF_0000);
        put(0x0000_FF00);
        put(0x0000_00FF);
        put(0xFF00_0000);
        put(LCS_SRGB);
        for _ in 0..9 {
            put(0); // endpoints, unused for sRGB
        }
        for _ in 0..3 {
            put(0); // gamma, unused for sRGB
        }
        put(LCS_GM_IMAGES);
        put(0); // profile offset
        put(0); // profile size
        put(0); // reserved
        for line in self.rgba.chunks_exact(width as usize * 4).rev() {
            for &[red, green, blue, alpha] in line.as_chunks::<4>().0 {
                dib.extend([blue, green, red, alpha]);
            }
        }
        dib
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A plain header for a bitmap of `bits` per pixel.
    fn header(width: i32, height: i32, bits: u16, compression: u32) -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend(40u32.to_le_bytes());
        dib.extend(width.to_le_bytes());
        dib.extend(height.to_le_bytes());
        dib.extend(1u16.to_le_bytes());
        dib.extend(bits.to_le_bytes());
        dib.extend(compression.to_le_bytes());
        dib.extend([0; 20]);
        dib
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    pub(crate) fn encoded(
        width: u32,
        height: u32,
        color: png::ColorType,
        depth: png::BitDepth,
        data: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        if color == png::ColorType::Indexed {
            encoder.set_palette([255, 0, 0, 0, 0, 255].as_slice());
        }
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    }

    /// A PNG wider than an image may be, which compresses to almost nothing.
    pub(crate) fn too_wide() -> Vec<u8> {
        let side = MAX_SIDE + 1;
        let row = vec![0; side as usize];
        encoded(
            side,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            &row,
        )
    }

    #[test]
    fn a_bottom_up_24_bit_bitmap_reads_with_its_row_padding() {
        // 3 by 2: each row is 9 bytes, padded to 12. The last row in the data is the top.
        let mut dib = header(3, 2, 24, BI_RGB);
        dib.extend([255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // bottom: white, black, black
        dib.extend([0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]); // top: red, green, blue
        let image = Image::from_dib(&dib).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        let expected: Vec<u8> = [RED, GREEN, BLUE, WHITE, [0, 0, 0, 255], [0, 0, 0, 255]].concat();
        assert_eq!(image.rgba(), expected);
    }

    #[test]
    fn a_32_bit_bitmap_with_no_alpha_is_opaque() {
        let mut dib = header(2, -1, 32, BI_RGB);
        dib.extend([0, 0, 255, 0, 255, 0, 0, 0]); // top-down: red, blue, alpha bytes 0
        assert_eq!(Image::from_dib(&dib).unwrap().rgba(), [RED, BLUE].concat());
    }

    #[test]
    fn a_v5_bitmap_with_its_masks_repeated_after_the_header_reads() {
        // As Windows makes it from a 2 by 1 bitmap: 124-byte header, masks again, then pixels.
        let mut dib = header(2, 1, 32, BI_BITFIELDS);
        dib[0..4].copy_from_slice(&124u32.to_le_bytes());
        let masks = [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF];
        dib.extend(masks.into_iter().chain([0]).flat_map(u32::to_le_bytes));
        dib.resize(124, 0);
        dib.extend(masks.into_iter().flat_map(u32::to_le_bytes));
        dib.extend([0, 0, 255, 0, 255, 0, 0, 0]); // red, blue
        assert_eq!(Image::from_dib(&dib).unwrap().rgba(), [RED, BLUE].concat());
    }

    #[test]
    fn transparency_survives_both_ways() {
        let pixels = [RED, [10, 20, 30, 128], [0, 0, 0, 0], WHITE].concat();
        let source = encoded(2, 2, png::ColorType::Rgba, png::BitDepth::Eight, &pixels);
        let image = Image::from_png(&source).unwrap();
        assert_eq!(image.rgba(), pixels);
        assert_eq!(Image::from_png(&image.png().unwrap()).unwrap(), image);

        let dib = image.dibv5();
        assert_eq!(dib.len(), 124 + 2 * 2 * 4);
        // Bottom-up BGRA: the first pixel stored is the bottom left.
        assert_eq!(&dib[124..128], &[0, 0, 0, 0]);
        assert_eq!(&dib[132..136], &[0, 0, 255, 255]);
        assert_eq!(Image::from_dib(&dib).unwrap(), image);
    }

    #[test]
    fn pngs_of_every_color_type_read_as_rgba() {
        let gray = encoded(
            2,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Sixteen,
            &[255, 255, 0, 0],
        );
        assert_eq!(
            Image::from_png(&gray).unwrap().rgba(),
            [WHITE, [0, 0, 0, 255]].concat()
        );
        let indexed = encoded(2, 1, png::ColorType::Indexed, png::BitDepth::Eight, &[1, 0]);
        assert_eq!(
            Image::from_png(&indexed).unwrap().rgba(),
            [BLUE, RED].concat()
        );
        let opaque = encoded(1, 1, png::ColorType::Rgba, png::BitDepth::Eight, &GREEN);
        let again = Image::from_png(&opaque).unwrap().png().unwrap();
        assert_eq!(Image::from_png(&again).unwrap().rgba(), GREEN);
    }

    #[test]
    fn a_large_png_is_encoded_again_for_size() {
        // Rows of one color each, unlike the row above, which only the slower encoding packs well.
        let rgba: Vec<u8> = (0..64u8)
            .flat_map(|row| [row.wrapping_mul(151), row.wrapping_mul(83), row, 255].repeat(64))
            .collect();
        let image = Image {
            width: 64,
            height: 64,
            rgba,
        };
        let quick = image.png().unwrap();
        assert_eq!(image.png_to_send(quick.len()).unwrap(), quick);
        let small = image.png_to_send(quick.len() - 1).unwrap();
        assert!(small.len() < quick.len());
        assert_eq!(Image::from_png(&small).unwrap(), image);
    }

    #[test]
    fn images_too_large_cut_short_or_not_images_read_as_nothing() {
        use LeftOut::{TooLarge, Unreadable};
        assert_eq!(png_from_dib(&header(100_000, 1, 24, BI_RGB)), Err(TooLarge));
        assert_eq!(
            png_from_dib(&header(8192, -8193, 32, BI_RGB)),
            Err(TooLarge)
        );
        // Claims a 4 by 4 picture and holds one row.
        let mut dib = header(4, 4, 32, BI_RGB);
        dib.extend([0; 16]);
        assert_eq!(png_from_dib(&dib), Err(Unreadable));
        // Palettes and compression are not read.
        assert_eq!(png_from_dib(&header(1, 1, 8, BI_RGB)), Err(Unreadable));
        assert_eq!(png_from_dib(&header(1, 1, 24, 1)), Err(Unreadable));

        assert!(Image::from_png(&too_wide()).is_none());
        assert_eq!(checked_png(too_wide()), Err(TooLarge));
        let opaque = encoded(2, 2, png::ColorType::Rgb, png::BitDepth::Eight, &[7; 12]);
        assert!(Image::from_png(&opaque[..opaque.len() - 20]).is_none());
        assert!(Image::from_png(b"GIF89a").is_none());
        assert_eq!(checked_png(b"GIF89a".to_vec()), Err(Unreadable));
        assert_eq!(checked_png(opaque.clone()), Ok(opaque));
    }
}
