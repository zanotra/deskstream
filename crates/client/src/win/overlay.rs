//! The overlay and the session menu drawn over the video with Direct2D, straight onto the swap
//! chain's buffer, so showing them costs no extra copy or frame, and leaves the window one swap
//! chain that can still flip straight to the display.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED,
    D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS,
    D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1CreateFactory,
    ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows_core::Interface;

use super::d3d::Device;
use crate::overlay::Image;

pub struct Overlay {
    context: ID2D1DeviceContext,
    /// The images last drawn, uploaded, by version.
    uploaded: Vec<(u64, ID2D1Bitmap1)>,
}

impl Overlay {
    pub fn new(device: &Device) -> Result<Self> {
        // SAFETY: COM calls on live interfaces with valid arguments.
        unsafe {
            // Direct2D shares the D3D device with the decoder, so it must lock it too.
            let factory: ID2D1Factory1 = D2D1CreateFactory(
                D2D1_FACTORY_TYPE_MULTI_THREADED,
                Some(&D2D1_FACTORY_OPTIONS::default()),
            )
            .context("could not start Direct2D")?;
            let dxgi: IDXGIDevice = device.device.cast()?;
            let context = factory
                .CreateDevice(&dxgi)?
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .context("could not create a Direct2D context")?;
            Ok(Self {
                context,
                uploaded: Vec::new(),
            })
        }
    }

    /// Draws `images` in order at their places on `target`, a swap chain buffer, pixel for
    /// pixel.
    pub fn draw(&mut self, target: &ID3D11Texture2D, images: &[&Image]) -> Result<()> {
        // Uploads stay while their image is drawn; a new version replaces its old one.
        self.uploaded
            .retain(|(version, _)| images.iter().any(|image| image.version == *version));
        for image in images {
            if !self
                .uploaded
                .iter()
                .any(|(version, _)| *version == image.version)
            {
                let bitmap = self.upload(image)?;
                self.uploaded.push((image.version, bitmap));
            }
        }
        // SAFETY: COM calls on live interfaces. The target bitmap wraps the buffer only while
        // drawing, and the target is cleared before the buffer is presented or resized.
        unsafe {
            let surface: IDXGISurface = target.cast()?;
            let target = self.context.CreateBitmapFromDxgiSurface(
                &surface,
                Some(&D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_IGNORE,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    colorContext: std::mem::ManuallyDrop::new(None),
                }),
            )?;
            self.context.SetTarget(&target);
            self.context.BeginDraw();
            for image in images {
                let Some((_, bitmap)) = self
                    .uploaded
                    .iter()
                    .find(|(version, _)| *version == image.version)
                else {
                    continue;
                };
                let (left, top) = (image.x as f32, image.y as f32);
                self.context.DrawBitmap(
                    bitmap,
                    Some(&D2D_RECT_F {
                        left,
                        top,
                        right: left + image.width as f32,
                        bottom: top + image.height as f32,
                    }),
                    image.opacity,
                    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    None,
                    None,
                );
            }
            let drawn = self.context.EndDraw(None, None);
            self.context.SetTarget(None);
            drawn.context("could not draw the overlay")
        }
    }

    fn upload(&self, image: &Image) -> Result<ID2D1Bitmap1> {
        // SAFETY: the new bitmap copies the image's pixels, which outlive the call.
        unsafe {
            self.context
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: image.width,
                        height: image.height,
                    },
                    Some(image.pixels.as_ptr().cast()),
                    image.width * 4,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                        colorContext: std::mem::ManuallyDrop::new(None),
                    },
                )
                .context("could not upload the overlay")
        }
    }
}
