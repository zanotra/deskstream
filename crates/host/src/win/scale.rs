//! Puts the captured desktop into one of the encoder's textures: a copy when the stream is the
//! display's size, else the GPU's video processor scales it.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_ARRAY_VPOV, D3D11_TEX2D_VPIV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2DARRAY, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows_core::Interface;

use super::display::Device;
use super::encoder::InputFrame;

struct Processor {
    /// The desktop's size it was made for.
    source: (u32, u32),
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// A copy of the desktop the processor reads, since Desktop Duplication's own texture
    /// cannot be bound as its input.
    desktop: ID3D11Texture2D,
    input: ID3D11VideoProcessorInputView,
    /// One output view per encoder texture, by the texture's address and index. The encoder's
    /// pool keeps its textures until it is dropped, and the scaler goes with it.
    outputs: HashMap<(usize, u32), ID3D11VideoProcessorOutputView>,
}

pub struct Scaler {
    target: (u32, u32),
    processor: Option<Processor>,
}

/// Outcome of copying one desktop frame out of Desktop Duplication before releasing it.
pub enum Captured {
    /// Desktop matched the stream's target size and was copied straight into the encoder frame.
    Ready(InputFrame),
    /// Desktop differed from the stream's target size and was staged in `Scaler`'s desktop
    /// texture; call [`Scaler::finish`] only once the pacer decides to encode this frame.
    NeedsScale,
}

impl Scaler {
    /// A scaler into pictures of `width` by `height`.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            target: (width, height),
            processor: None,
        }
    }

    /// Copies `source`, the desktop as Desktop Duplication gave it, out of the duplicated surface.
    /// Same-size frames land straight in an encoder frame (`reuse` or `alloc()`); scaled frames
    /// only stage the raw desktop so `VideoProcessorBlt` is deferred until the frame is actually
    /// encoded.
    pub fn capture(
        &mut self,
        device: &Device,
        source: &ID3D11Texture2D,
        reuse: Option<InputFrame>,
        alloc: impl FnOnce() -> Result<InputFrame, String>,
    ) -> Result<Captured, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain query into a local.
        unsafe { source.GetDesc(&mut desc) };
        let source_size = (desc.Width, desc.Height);
        if source_size == self.target {
            let frame = match reuse {
                Some(frame) => frame,
                None => alloc()?,
            };
            let (texture, index) = frame.texture();
            // SAFETY: both textures are BGRA of the same size on this device.
            unsafe {
                device
                    .context
                    .CopySubresourceRegion(texture, index, 0, 0, 0, source, 0, None);
            }
            return Ok(Captured::Ready(frame));
        }
        drop(reuse);
        if self
            .processor
            .as_ref()
            .is_none_or(|processor| processor.source != source_size)
        {
            self.processor = Some(
                Processor::new(device, source_size, self.target)
                    .map_err(|error| format!("could not scale the desktop: {error}"))?,
            );
        }
        let processor = self.processor.as_mut().expect("made above");
        processor.stage(device, source);
        Ok(Captured::NeedsScale)
    }

    /// Scales the last staged desktop frame into `target`.
    pub fn finish(&mut self, target: &InputFrame) -> Result<(), String> {
        let processor = self
            .processor
            .as_mut()
            .ok_or_else(|| "no staged desktop frame to scale".to_owned())?;
        let (texture, index) = target.texture();
        processor
            .blit(texture, index)
            .map_err(|error| format!("could not scale the desktop: {error}"))
    }
}

impl Processor {
    fn new(device: &Device, source: (u32, u32), target: (u32, u32)) -> windows_core::Result<Self> {
        let video: ID3D11VideoDevice = device.device.cast()?;
        let context: ID3D11VideoContext = device.context.cast()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputWidth: source.0,
            InputHeight: source.1,
            OutputWidth: target.0,
            OutputHeight: target.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            ..Default::default()
        };
        let desktop_desc = D3D11_TEXTURE2D_DESC {
            Width: source.0,
            Height: source.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        // SAFETY: COM calls on live interfaces with descriptions that outlive them.
        unsafe {
            let enumerator = video.CreateVideoProcessorEnumerator(&content)?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            let mut desktop = None;
            device
                .device
                .CreateTexture2D(&desktop_desc, None, Some(&mut desktop))?;
            let desktop = desktop.ok_or_else(windows_core::Error::empty)?;
            let mut input = None;
            video.CreateVideoProcessorInputView(
                &desktop,
                &enumerator,
                &input_desc,
                Some(&mut input),
            )?;
            let input = input.ok_or_else(windows_core::Error::empty)?;
            // Both sides are full-range RGB, the zeroed colour space; only the size changes.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            let whole = RECT {
                left: 0,
                top: 0,
                right: target.0 as i32,
                bottom: target.1 as i32,
            };
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&whole));
            // D3D11 defines an unset destination as empty, which writes nothing; NVIDIA's driver
            // fills the target anyway, others need not.
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&whole));
            Ok(Self {
                source,
                video,
                context,
                enumerator,
                processor,
                desktop,
                input,
                outputs: HashMap::new(),
            })
        }
    }

    fn stage(&self, device: &Device, source: &ID3D11Texture2D) {
        // SAFETY: `self.desktop` matches `source`'s size and format on this device.
        unsafe {
            device.context.CopyResource(&self.desktop, source);
        }
    }

    fn blit(&mut self, texture: &ID3D11Texture2D, index: u32) -> windows_core::Result<()> {
        let key = (texture.as_raw() as usize, index);
        if !self.outputs.contains_key(&key) {
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                        MipSlice: 0,
                        FirstArraySlice: index,
                        ArraySize: 1,
                    },
                },
            };
            let mut view = None;
            // SAFETY: the texture is a live render target of the encoder's pool.
            unsafe {
                self.video.CreateVideoProcessorOutputView(
                    texture,
                    &self.enumerator,
                    &desc,
                    Some(&mut view),
                )?;
            }
            self.outputs
                .insert(key, view.ok_or_else(windows_core::Error::empty)?);
        }
        let output = &self.outputs[&key];
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: `self.input` views `self.desktop`, which was populated by `stage`, and the
        // stream's view is released below once `VideoProcessorBlt` has returned.
        let blitted = unsafe {
            self.context
                .VideoProcessorBlt(&self.processor, output, 0, &streams)
        };
        let [mut stream] = streams;
        // SAFETY: taken once, after its last use.
        drop(unsafe { ManuallyDrop::take(&mut stream.pInputSurface) });
        blitted
    }
}
