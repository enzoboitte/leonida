//! The title's render targets as Metal textures, and its presents on the
//! window: the first part of drawing on macOS. A resource gets a Metal
//! texture of its size and format the first time a view of it is used;
//! `ClearRenderTargetView` clears that texture, and a present draws the
//! plane's texture into the window's layer, scaled to it.
//!
//! shortcut: work runs when the title records it, not when it executes the
//! list, and only clears write the textures so far; run draws in lists and
//! keep the console's order when draws are translated to Metal.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLibrary,
    MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLStorageMode,
    MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

use crate::object::This;

type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

/// The Metal state shared by every list and queue of the title.
struct Gpu {
    device: crate::metal::Device,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    /// Draws a texture into a BGRA8 image, scaled.
    show: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    textures: Mutex<HashMap<usize, Texture>>,
    layer: Mutex<Option<Retained<CAMetalLayer>>>,
}

// SAFETY: Metal devices, queues, pipelines and textures may be used from
// any thread; the layer is only touched under its lock.
unsafe impl Send for Gpu {}
// SAFETY: as above.
unsafe impl Sync for Gpu {}

const SHOW: &str = r"
#include <metal_stdlib>
using namespace metal;
struct V { float4 position [[position]]; float2 uv; };
vertex V show_vertex(uint id [[vertex_id]]) {
    float2 uv = float2((id << 1) & 2, id & 2);
    V v;
    v.position = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
    v.uv = uv;
    return v;
}
fragment float4 show_fragment(V in [[stage_in]], texture2d<float> t [[texture(0)]]) {
    constexpr sampler s(filter::linear, address::clamp_to_edge);
    return float4(t.sample(s, in.uv).rgb, 1);
}
";

fn gpu() -> Option<&'static Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    GPU.get_or_init(|| match make() {
        Ok(g) => Some(g),
        Err(e) => {
            tracing::warn!("Metal: no presentation: {e}");
            None
        }
    })
    .as_ref()
}

fn make() -> Result<Gpu, String> {
    let device = crate::metal::device().ok_or("no Metal device")?;
    let queue = device.newCommandQueue().ok_or("no command queue")?;
    let library = device
        .newLibraryWithSource_options_error(&NSString::from_str(SHOW), None)
        .map_err(|e| e.localizedDescription().to_string())?;
    let function = |name: &str| {
        library
            .newFunctionWithName(&NSString::from_str(name))
            .ok_or(format!("no {name}"))
    };
    let pipeline = MTLRenderPipelineDescriptor::new();
    let (vertex, fragment) = (function("show_vertex")?, function("show_fragment")?);
    pipeline.setVertexFunction(Some(&vertex));
    pipeline.setFragmentFunction(Some(&fragment));
    // SAFETY: attachment 0 always exists.
    unsafe { pipeline.colorAttachments().objectAtIndexedSubscript(0) }
        .setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    let show = device
        .newRenderPipelineStateWithDescriptor_error(&pipeline)
        .map_err(|e| e.localizedDescription().to_string())?;
    Ok(Gpu {
        device,
        queue,
        show,
        textures: Mutex::new(HashMap::new()),
        layer: Mutex::new(None),
    })
}

/// Shows presents in `layer` (the window's) from now on.
pub fn attach(layer: &CAMetalLayer) {
    if let Some(g) = gpu() {
        *g.layer.lock().unwrap_or_else(|e| e.into_inner()) = Some(layer.retain());
    }
}

/// Metal's format for a DXGI format the title renders to, if we have one.
fn pixel_format(dxgi: u32) -> Option<MTLPixelFormat> {
    Some(match dxgi {
        2 => MTLPixelFormat::RGBA32Float,
        10 | 116 | 117 => MTLPixelFormat::RGBA16Float,
        24 => MTLPixelFormat::RGB10A2Unorm,
        26 => MTLPixelFormat::RG11B10Float,
        28 => MTLPixelFormat::RGBA8Unorm,
        29 => MTLPixelFormat::RGBA8Unorm_sRGB,
        87 => MTLPixelFormat::BGRA8Unorm,
        91 => MTLPixelFormat::BGRA8Unorm_sRGB,
        _ => return None,
    })
}

const TEXTURE_2D: u32 = 3;

/// The Metal texture of `resource`, made on first use. `None` for what is
/// not a 2D target of a format we know.
fn texture(g: &Gpu, resource: This) -> Option<Texture> {
    let key = resource as usize;
    let mut textures = g.textures.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = textures.get(&key) {
        return Some(t.clone());
    }
    let (dimension, width, height, _, format) = crate::resource::texture_shape(resource);
    let pixel = pixel_format(format)?;
    if dimension != TEXTURE_2D || width == 0 || height == 0 {
        return None;
    }
    // SAFETY: a plain 2D descriptor.
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            pixel,
            width as usize,
            height as usize,
            false,
        )
    };
    desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    desc.setStorageMode(MTLStorageMode::Private);
    let made = g.device.newTextureWithDescriptor(&desc)?;
    textures.insert(key, made.clone());
    Some(made)
}

/// `ClearRenderTargetView` of the view at `handle`.
pub(crate) fn clear(handle: u64, color: [f32; 4]) {
    let (Some(g), Some(record)) = (gpu(), crate::descriptor::rtv_record(handle)) else {
        return;
    };
    let Some(target) = texture(g, record.resource) else {
        return;
    };
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: attachment 0 always exists.
    let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(&target));
    attachment.setLoadAction(MTLLoadAction::Clear);
    attachment.setStoreAction(MTLStoreAction::Store);
    let [red, green, blue, alpha] = color.map(f64::from);
    attachment.setClearColor(MTLClearColor {
        red,
        green,
        blue,
        alpha,
    });
    if let Some(commands) = g.queue.commandBuffer() {
        if let Some(encoder) = commands.renderCommandEncoderWithDescriptor(&pass) {
            encoder.endEncoding();
        }
        commands.commit();
    }
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| tracing::info!(?color, "Metal: first render target clear"));
}

/// A present of `resource`: drawn into the window's next image. Without a
/// window (or a texture for it) nothing is shown.
pub(crate) fn present(resource: This) -> bool {
    let Some(g) = gpu() else { return false };
    let Some(source) = texture(g, resource) else {
        return false;
    };
    let layer = g.layer.lock().unwrap_or_else(|e| e.into_inner());
    let Some(layer) = layer.as_ref() else {
        return false;
    };
    let Some(drawable) = layer.nextDrawable() else {
        return false;
    };
    let pass = MTLRenderPassDescriptor::new();
    // SAFETY: attachment 0 always exists.
    let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setTexture(Some(&drawable.texture()));
    attachment.setLoadAction(MTLLoadAction::DontCare);
    attachment.setStoreAction(MTLStoreAction::Store);
    let Some(commands) = g.queue.commandBuffer() else {
        return false;
    };
    let Some(encoder) = commands.renderCommandEncoderWithDescriptor(&pass) else {
        return false;
    };
    encoder.setRenderPipelineState(&g.show);
    // SAFETY: texture slot 0, as the fragment function reads it; a full-screen
    // triangle of three vertices made from their ids.
    unsafe {
        encoder.setFragmentTexture_atIndex(Some(&source), 0);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
    }
    encoder.endEncoding();
    commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
    commands.commit();
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        let (w, h) = (source.width(), source.height());
        tracing::info!(w, h, format = ?source.pixelFormat(), "Metal: first frame shown in the window");
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_the_title_renders_to_have_metal_ones() {
        assert_eq!(pixel_format(28), Some(MTLPixelFormat::RGBA8Unorm));
        assert_eq!(pixel_format(10), Some(MTLPixelFormat::RGBA16Float));
        assert_eq!(pixel_format(45), None, "depth is not a colour target");
    }

    #[test]
    fn the_show_pipeline_compiles() {
        if crate::metal::device().is_none() {
            return;
        }
        assert!(make().is_ok(), "{:?}", make().err());
    }
}
