//! Text drawn over the video with Direct2D, straight onto the swap chain's buffer, so showing it
//! costs no extra copy or frame.

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS,
    D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1CreateFactory, ID2D1DeviceContext, ID2D1Factory1,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_METRICS, DWriteCreateFactory, IDWriteFactory,
    IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows_core::{Interface, w};

use super::d3d::Device;
use crate::settings::Corner;

pub struct Overlay {
    corner: Corner,
    context: ID2D1DeviceContext,
    writer: IDWriteFactory,
    background: ID2D1SolidColorBrush,
    text: ID2D1SolidColorBrush,
    /// The format for the last font size, which follows the window's height.
    format: Option<(u32, IDWriteTextFormat)>,
}

impl Overlay {
    pub fn new(device: &Device, corner: Corner) -> Result<Self> {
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
            let writer: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .context("could not start DirectWrite")?;
            let background = context.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.7,
                },
                None,
            )?;
            let text = context.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                },
                None,
            )?;
            Ok(Self {
                corner,
                context,
                writer,
                background,
                text,
                format: None,
            })
        }
    }

    /// Draws `lines` in its corner of `target`, a swap chain buffer of `size` pixels.
    pub fn draw(&mut self, target: &ID3D11Texture2D, size: (u32, u32), lines: &str) -> Result<()> {
        let (width, height) = (size.0 as f32, size.1);
        // Readable from across a desk on any screen: about 50 lines to the window's height.
        let size = (height / 50).max(14);
        let format = self.format(size)?;
        let text: Vec<u16> = lines.encode_utf16().collect();
        // SAFETY: COM calls on live interfaces. The bitmap wraps the buffer only while drawing,
        // and the target is cleared before the buffer is presented or resized.
        unsafe {
            let layout = self
                .writer
                .CreateTextLayout(&text, &format, f32::MAX, f32::MAX)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let margin = size as f32 * 0.6;
            let surface: IDXGISurface = target.cast()?;
            let bitmap = self.context.CreateBitmapFromDxgiSurface(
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
            self.context.SetTarget(&bitmap);
            self.context.BeginDraw();
            let (panel_width, panel_height) =
                (metrics.width + 2.0 * margin, metrics.height + 2.0 * margin);
            let left = match self.corner {
                Corner::TopLeft | Corner::BottomLeft => 0.0,
                Corner::TopRight | Corner::BottomRight => (width - panel_width).max(0.0),
            };
            let top = match self.corner {
                Corner::TopLeft | Corner::TopRight => 0.0,
                Corner::BottomLeft | Corner::BottomRight => (height as f32 - panel_height).max(0.0),
            };
            let panel = D2D_RECT_F {
                left,
                top,
                right: left + panel_width,
                bottom: top + panel_height,
            };
            self.context.FillRectangle(&panel, &self.background);
            self.context.DrawText(
                &text,
                &format,
                &D2D_RECT_F {
                    left: left + margin,
                    top: top + margin,
                    right: panel.right,
                    bottom: panel.bottom,
                },
                &self.text,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                Default::default(),
            );
            let drawn = self.context.EndDraw(None, None);
            self.context.SetTarget(None);
            drawn.context("could not draw the stats")
        }
    }

    fn format(&mut self, size: u32) -> Result<IDWriteTextFormat> {
        if let Some((cached, format)) = &self.format
            && *cached == size
        {
            return Ok(format.clone());
        }
        // SAFETY: COM call with static strings.
        let format = unsafe {
            self.writer.CreateTextFormat(
                w!("Consolas"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size as f32,
                w!("en-us"),
            )
        }
        .context("could not load the stats font")?;
        self.format = Some((size, format.clone()));
        Ok(format)
    }
}
