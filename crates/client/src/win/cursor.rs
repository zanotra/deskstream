//! The host's pointer as a Windows cursor, so the PC draws it at the PC's own pointer position
//! instead of waiting for it to come back in the video.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HCURSOR, ICONINFO};

use crate::pointer::Scaled;

/// A cursor this process made and destroys when dropped. Replace it as the shown cursor before
/// dropping it.
pub struct OwnedCursor(HCURSOR);

impl OwnedCursor {
    pub fn new(pointer: &Scaled) -> Result<Self> {
        let (width, height) = (pointer.width as i32, pointer.height as i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative height means rows run from the top.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: valid description and out pointer. The section holds width * height 32-bit
        // pixels with no row padding, which is what `bgra` holds.
        let color = Bitmap(unsafe {
            let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("could not create the pointer's picture")?;
            std::ptr::copy_nonoverlapping(
                pointer.bgra.as_ptr(),
                bits.cast::<u8>(),
                pointer.bgra.len(),
            );
            color
        });
        // Windows ignores the mask for pictures with alpha, but needs one. Zero leaves every
        // pixel to the picture. Mask rows are padded to 16 bits.
        let mask_bits =
            vec![0u8; pointer.height as usize * pointer.width.div_ceil(16) as usize * 2];
        // SAFETY: `mask_bits` covers the whole one-bit bitmap.
        let mask =
            Bitmap(unsafe { CreateBitmap(width, height, 1, 1, Some(mask_bits.as_ptr().cast())) });
        anyhow::ensure!(!mask.0.is_invalid(), "could not create the pointer's mask");
        let icon = ICONINFO {
            fIcon: false.into(),
            xHotspot: pointer.hot_x,
            yHotspot: pointer.hot_y,
            hbmMask: mask.0,
            hbmColor: color.0,
        };
        // SAFETY: both bitmaps are live; the cursor keeps its own copies of them.
        let cursor =
            unsafe { CreateIconIndirect(&icon) }.context("could not create the pointer")?;
        Ok(Self(HCURSOR(cursor.0)))
    }

    pub fn handle(&self) -> HCURSOR {
        self.0
    }
}

impl Drop for OwnedCursor {
    fn drop(&mut self) {
        // SAFETY: this process created the cursor and nothing else destroys it. Failure leaks one
        // small cursor, which the process's exit reclaims.
        let _ = unsafe { DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(self.0.0)) };
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: the bitmap is ours and selected into no device context.
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}
