//! Drawing decoded pictures with Metal: both planes of the decoder's pixel buffer sampled as
//! textures without a copy, turned to RGB with the picture's own matrix and range, and scaled
//! into the target letterboxed on black.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use anyhow::{Context, Result};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture};
use objc2_core_video::{CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidthOfPlane};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLibrary,
    MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLStoreAction,
    MTLTexture, MTLViewport,
};

use super::decoder::Picture;
use crate::geometry::letterbox;
use crate::yuv;

const SHADERS: &str = r"
#include <metal_stdlib>
using namespace metal;

struct Corner {
    float4 position [[position]];
    float2 at;
};

// A quad over the viewport as a four-vertex strip, texture coordinates from the top left.
vertex Corner corners(uint id [[vertex_id]]) {
    float2 at = float2(id & 1, id >> 1);
    return Corner { float4(at.x * 2 - 1, 1 - at.y * 2, 0, 1), at };
}

struct Rows {
    float4 r;
    float4 g;
    float4 b;
};

fragment float4 to_rgb(
    Corner in [[stage_in]],
    texture2d<float> luma [[texture(0)]],
    texture2d<float> chroma [[texture(1)]],
    constant Rows& rows [[buffer(0)]]
) {
    constexpr sampler linear(filter::linear, address::clamp_to_edge);
    float4 ycc = float4(luma.sample(linear, in.at).r, chroma.sample(linear, in.at).rg, 1);
    return float4(saturate(float3(dot(rows.r, ycc), dot(rows.g, ycc), dot(rows.b, ycc))), 1);
}
";

pub type Device = ProtocolObject<dyn MTLDevice>;

pub struct Converter {
    pub device: Retained<Device>,
    pub queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    cache: CFRetained<CVMetalTextureCache>,
}

// SAFETY: Metal's device, queue and pipeline are for any thread. Core Video's texture cache belongs
// to no thread, so any may use or release it, but only one at a time: this is not Sync, and has one
// owner.
unsafe impl Send for Converter {}

impl Converter {
    /// Compiles the shaders for drawing into BGRA targets.
    pub fn new(device: Retained<Device>) -> Result<Self> {
        let queue = device
            .newCommandQueue()
            .context("Metal made no command queue")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SHADERS), None)
            .map_err(|error| anyhow::anyhow!("the shaders did not compile: {error}"))?;
        let function = |name: &str| {
            library
                .newFunctionWithName(&NSString::from_str(name))
                .with_context(|| format!("the shaders have no {name}"))
        };
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&*function("corners")?));
        descriptor.setFragmentFunction(Some(&*function("to_rgb")?));
        // SAFETY: index 0 is the one attachment the pipeline draws to.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|error| anyhow::anyhow!("Metal made no render pipeline: {error}"))?;
        let mut cache: *mut CVMetalTextureCache = ptr::null_mut();
        // SAFETY: a live device and an out pointer for the cache.
        let status = unsafe {
            CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache))
        };
        anyhow::ensure!(status == 0, "could not make a texture cache ({status})");
        // SAFETY: the create call returned a +1 reference.
        let cache =
            unsafe { CFRetained::from_raw(NonNull::new(cache).context("no texture cache")?) };
        Ok(Self {
            device,
            queue,
            pipeline,
            cache,
        })
    }

    /// Encodes drawing `picture` letterboxed on black into `target` onto `commands`. Returns the
    /// textures the GPU reads, which must outlive the commands.
    pub fn draw(
        &self,
        commands: &ProtocolObject<dyn MTLCommandBuffer>,
        picture: &Picture,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<[CFRetained<CVMetalTexture>; 2]> {
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        // SAFETY: index 0 is the pass's one colour attachment.
        let colour = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        colour.setTexture(Some(target));
        colour.setLoadAction(MTLLoadAction::Clear);
        colour.setClearColor(MTLClearColor {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 1.0,
        });
        colour.setStoreAction(MTLStoreAction::Store);
        let encoder = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .context("Metal made no render encoder")?;
        let luma = self.plane(picture, 0, picture.layout.luma)?;
        let chroma = self.plane(picture, 1, picture.layout.chroma)?;
        let (width, height) = (target.width() as u32, target.height() as u32);
        let area = letterbox(width, height, picture.size.0, picture.size.1);
        let rows = yuv::to_rgb(picture.samples);
        encoder.setRenderPipelineState(&self.pipeline);
        encoder.setViewport(MTLViewport {
            originX: f64::from(area.left),
            originY: f64::from(area.top),
            width: f64::from(area.width),
            height: f64::from(area.height),
            znear: 0.0,
            zfar: 1.0,
        });
        // SAFETY: the textures and the rows outlive the encoding, which copies the rows; the
        // indices match the fragment shader's.
        unsafe {
            encoder.setFragmentTexture_atIndex(
                Some(&*CVMetalTextureGetTexture(&luma).context("no luma texture")?),
                0,
            );
            encoder.setFragmentTexture_atIndex(
                Some(&*CVMetalTextureGetTexture(&chroma).context("no chroma texture")?),
                1,
            );
            encoder.setFragmentBytes_length_atIndex(
                NonNull::from(&rows).cast::<c_void>(),
                size_of_val(&rows),
                0,
            );
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
        }
        encoder.endEncoding();
        Ok([luma, chroma])
    }

    pub fn flush(&self) {
        self.cache.flush(0);
    }

    /// Plane `index` of the picture's pixel buffer as a texture of `format`, without a copy.
    fn plane(
        &self,
        picture: &Picture,
        index: usize,
        format: MTLPixelFormat,
    ) -> Result<CFRetained<CVMetalTexture>> {
        let width = CVPixelBufferGetWidthOfPlane(&picture.buffer, index);
        let height = CVPixelBufferGetHeightOfPlane(&picture.buffer, index);
        let mut texture: *mut CVMetalTexture = ptr::null_mut();
        // SAFETY: an IOSurface-backed pixel buffer the decoder made Metal-compatible, a plane it
        // has, and an out pointer.
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.cache,
                &picture.buffer,
                None,
                format,
                width,
                height,
                index,
                NonNull::from(&mut texture),
            )
        };
        anyhow::ensure!(
            status == 0,
            "could not map plane {index} of a {} picture ({status})",
            picture.layout.name
        );
        // SAFETY: the create call returned a +1 reference.
        Ok(unsafe { CFRetained::from_raw(NonNull::new(texture).context("no plane texture")?) })
    }
}
