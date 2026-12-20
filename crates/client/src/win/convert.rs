//! Color conversion and scaling of decoded NV12 pictures into an RGB target with the D3D11 video
//! processor: fixed-function hardware, so presenting costs no shader work.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_VIDEO_COLOR,
    D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows_core::Interface;

use super::decoder::{OutputFormat, Picture};
use crate::geometry::Rect;

/// Decoders cycle through a small pool of textures; views onto more slices than this are
/// recreated rather than kept.
const MAX_INPUT_VIEWS: usize = 64;

struct Processor {
    input_size: (u32, u32),
    output_size: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    format: Option<OutputFormat>,
    outputs: Vec<(usize, ID3D11VideoProcessorOutputView)>,
    inputs: Vec<(usize, u32, ID3D11VideoProcessorInputView)>,
}

pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    processor: Option<Processor>,
}

pub fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc writes the description of a live texture.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// The processor's color-space bit field: Usage, RGB_Range, YCbCr_Matrix, YCbCr_xvYCC, then
/// two bits of Nominal_Range.
fn input_color_space(format: &OutputFormat) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    let matrix_709 = if format.bt601 { 0 } else { 1 << 2 };
    let range = if format.full_range { 2 << 4 } else { 1 << 4 };
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: matrix_709 | range,
    }
}

impl Converter {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        Ok(Self {
            device: device
                .cast()
                .context("the D3D11 device has no video processing")?,
            context: context
                .cast()
                .context("the D3D11 context has no video processing")?,
            processor: None,
        })
    }

    pub fn clear_inputs(&mut self) {
        if let Some(processor) = &mut self.processor {
            processor.inputs.clear();
        }
    }

    pub fn clear_outputs(&mut self) {
        if let Some(processor) = &mut self.processor {
            processor.outputs.clear();
        }
    }

    /// A view the processor can draw into, for a render-target texture.
    pub fn output_view(
        &mut self,
        target: &ID3D11Texture2D,
        size: (u32, u32),
        input_size: (u32, u32),
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let device = self.device.clone();
        let processor = self.processor(input_size, size)?;
        let key = target.as_raw() as usize;
        if let Some((_, view)) = processor.outputs.iter().find(|(id, _)| *id == key) {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: the texture and enumerator are live and the description is valid.
        unsafe {
            device.CreateVideoProcessorOutputView(
                target,
                &processor.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .context("could not draw into the window's buffer")?;
        let view = view.context("no output view")?;
        processor.outputs.push((key, view.clone()));
        Ok(view)
    }

    fn processor(
        &mut self,
        input_size: (u32, u32),
        output_size: (u32, u32),
    ) -> Result<&mut Processor> {
        let stale = self.processor.as_ref().is_none_or(|current| {
            current.input_size != input_size || current.output_size != output_size
        });
        if stale {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: input_size.0,
                InputHeight: input_size.1,
                OutputWidth: output_size.0,
                OutputHeight: output_size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                ..Default::default()
            };
            // SAFETY: COM calls on the live video device with a valid description.
            let (enumerator, processor) = unsafe {
                let enumerator = self
                    .device
                    .CreateVideoProcessorEnumerator(&desc)
                    .context("no video processor for this size")?;
                let processor = self
                    .device
                    .CreateVideoProcessor(&enumerator, 0)
                    .context("could not create a video processor")?;
                // Render as decoded: no denoising or other enhancement adding latency.
                self.context
                    .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                self.context.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                // Full-range RGB out.
                self.context.VideoProcessorSetOutputColorSpace(
                    &processor,
                    &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
                );
                let black = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                };
                self.context
                    .VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
                (enumerator, processor)
            };
            self.processor = Some(Processor {
                input_size,
                output_size,
                enumerator,
                processor,
                format: None,
                inputs: Vec::new(),
                outputs: Vec::new(),
            });
        }
        self.processor.as_mut().context("no video processor")
    }

    /// Draws `picture` into `dest` of the target, filling the rest of the target black.
    pub fn draw(
        &mut self,
        picture: &Picture,
        target: &ID3D11VideoProcessorOutputView,
        target_size: (u32, u32),
        dest: Rect,
    ) -> Result<()> {
        let input_size = texture_size(&picture.texture);
        let device = self.device.clone();
        let context = self.context.clone();
        let processor = self.processor(input_size, target_size)?;
        // SAFETY: COM calls on live interfaces; the stream struct's views are released once
        // after the call through ManuallyDrop.
        unsafe {
            if processor.format != Some(picture.format) {
                tracing::info!(
                    range = if picture.format.full_range {
                        "full"
                    } else {
                        "video"
                    },
                    matrix = if picture.format.bt601 {
                        "BT.601"
                    } else {
                        "BT.709"
                    },
                    "converting decoded pictures"
                );
                context.VideoProcessorSetStreamColorSpace(
                    &processor.processor,
                    0,
                    &input_color_space(&picture.format),
                );
                context.VideoProcessorSetStreamSourceRect(
                    &processor.processor,
                    0,
                    true,
                    Some(&picture.format.visible),
                );
                processor.format = Some(picture.format);
            }
            let dest = RECT {
                left: dest.left,
                top: dest.top,
                right: dest.right(),
                bottom: dest.bottom(),
            };
            context.VideoProcessorSetStreamDestRect(&processor.processor, 0, true, Some(&dest));
            let full = RECT {
                left: 0,
                top: 0,
                right: target_size.0 as i32,
                bottom: target_size.1 as i32,
            };
            context.VideoProcessorSetOutputTargetRect(&processor.processor, true, Some(&full));

            let key = picture.texture.as_raw() as usize;
            let view = match processor
                .inputs
                .iter()
                .find(|(texture, index, _)| *texture == key && *index == picture.index)
            {
                Some((_, _, view)) => view.clone(),
                None => {
                    let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: picture.index,
                            },
                        },
                    };
                    let mut view = None;
                    device
                        .CreateVideoProcessorInputView(
                            &picture.texture,
                            &processor.enumerator,
                            &desc,
                            Some(&mut view),
                        )
                        .context("could not read the decoded picture")?;
                    let view = view.context("no input view")?;
                    if processor.inputs.len() >= MAX_INPUT_VIEWS {
                        processor.inputs.clear();
                    }
                    processor.inputs.push((key, picture.index, view.clone()));
                    view
                }
            };
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(view)),
                ..Default::default()
            };
            let mut streams = [stream];
            let result = context.VideoProcessorBlt(&processor.processor, target, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.context("could not draw the picture")
        }
    }
}
