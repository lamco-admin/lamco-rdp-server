//! BGRA to NV12 on the GPU, for a picture that arrived as a Vulkan texture:
//! two render passes, one into each plane of an NV12 texture, with the
//! full-range BT.709 matrix the encoder's VUI declares (the same
//! coefficients as [`crate::h264::color_convert::ColorMatrix::BT709`] on the
//! CPU path). The chroma pass samples the source at the centre of each 2 by
//! 2 block with linear filtering, which averages the four texels.

use std::sync::Arc;

/// The conversion shader: a full-screen triangle, the luma pass writing one
/// `R8Unorm` plane and the chroma pass one `Rg8Unorm` plane.
pub(super) const SHADER: &str = r"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) tex_coords: vec2<f32>,
}

const VERTICES: array<vec3<f32>, 3> = array<vec3<f32>, 3>(
    vec3<f32>(-3.0, 1.0, 0.0),
    vec3<f32>(1.0, -3.0, 0.0),
    vec3<f32>(1.0, 1.0, 0.0),
);

const TEXTURE_COORDS: array<vec2<f32>, 3> = array<vec2<f32>, 3>(
    vec2<f32>(-1.0, 0.0),
    vec2<f32>(1.0, 2.0),
    vec2<f32>(1.0, 0.0),
);

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOutput {
    var output: VertexOutput;
    output.position = vec4(VERTICES[idx], 1.0);
    output.tex_coords = TEXTURE_COORDS[idx];
    return output;
}

@group(0) @binding(0) var source: texture_2d<f32>;
@group(1) @binding(0) var source_sampler: sampler;

// Full-range BT.709: Y in 0..255, chroma centred on 128.
@fragment
fn fs_luma(input: VertexOutput) -> @location(0) f32 {
    let c = textureSample(source, source_sampler, input.tex_coords);
    return clamp(0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b, 0.0, 1.0);
}

@fragment
fn fs_chroma(input: VertexOutput) -> @location(0) vec2<f32> {
    let c = textureSample(source, source_sampler, input.tex_coords);
    let u = -0.1146 * c.r - 0.3854 * c.g + 0.5 * c.b + 0.5;
    let v = 0.5 * c.r - 0.4542 * c.g - 0.0458 * c.b + 0.5;
    return clamp(vec2(u, v), vec2(0.0, 0.0), vec2(1.0, 1.0));
}
";

/// An NV12 texture the encoder reads, with the views the conversion renders
/// into.
pub(super) struct Nv12Target {
    pub(super) texture: wgpu::Texture,
    luma: wgpu::TextureView,
    chroma: wgpu::TextureView,
}

impl Nv12Target {
    /// `COPY_DST` for the NV12 upload path, `RENDER_ATTACHMENT` for the
    /// conversion, `COPY_SRC` for the encoder, which copies the picture into
    /// its own input image on the GPU.
    pub(super) fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("lamco encoder input (NV12)"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::NV12,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let plane = |aspect, format| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: None,
                format: Some(format),
                dimension: Some(wgpu::TextureViewDimension::D2),
                usage: None,
                aspect,
                base_mip_level: 0,
                mip_level_count: None,
                base_array_layer: 0,
                array_layer_count: None,
            })
        };
        let luma = plane(wgpu::TextureAspect::Plane0, wgpu::TextureFormat::R8Unorm);
        let chroma = plane(wgpu::TextureAspect::Plane1, wgpu::TextureFormat::Rg8Unorm);
        Self {
            texture,
            luma,
            chroma,
        }
    }
}

/// The two pipelines and the sampler, built once per encoder.
pub(super) struct Converter {
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
    source_layout: wgpu::BindGroupLayout,
    sampler: wgpu::BindGroup,
    device: Arc<wgpu::Device>,
}

impl Converter {
    pub(super) fn new(device: &Arc<wgpu::Device>) -> Self {
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lamco bgra source"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let sampler_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lamco bgra sampler"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            }],
        });
        let sampler_object = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lamco bgra sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let sampler = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lamco bgra sampler"),
            layout: &sampler_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Sampler(&sampler_object),
            }],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lamco bgra to nv12"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lamco bgra to nv12"),
            bind_group_layouts: &[Some(&source_layout), Some(&sampler_layout)],
            immediate_size: 0,
        });
        let pipeline = |entry: &str, format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("lamco bgra to nv12 plane"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(format.into())],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            luma: pipeline("fs_luma", wgpu::TextureFormat::R8Unorm),
            chroma: pipeline("fs_chroma", wgpu::TextureFormat::Rg8Unorm),
            source_layout,
            sampler,
            device: Arc::clone(device),
        }
    }

    /// Record the conversion of `source` (a BGRA texture with
    /// `TEXTURE_BINDING`) into `target`.
    pub(super) fn record(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
        target: &Nv12Target,
    ) {
        let view = source.create_view(&wgpu::TextureViewDescriptor::default());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lamco bgra source"),
            layout: &self.source_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        for (pipeline, plane) in [(&self.luma, &target.luma), (&self.chroma, &target.chroma)] {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("lamco bgra to nv12 plane"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: plane,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &bind, &[]);
            pass.set_bind_group(1, &self.sampler, &[]);
            pass.set_pipeline(pipeline);
            pass.draw(0..3, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::color_convert::ColorMatrix;

    /// The shader's constants are the CPU path's BT.709 coefficients.
    #[test]
    fn the_shader_uses_the_cpu_paths_matrix() {
        let (kr, kg, kb) = ColorMatrix::BT709.luma_coefficients();
        for k in [kr, kg, kb] {
            assert!(SHADER.contains(&format!("{k}")), "luma coefficient {k}");
        }
        // The chroma rows of the same matrix, as the fixed-point table has them.
        for row in [
            "-0.1146 * c.r - 0.3854 * c.g + 0.5 * c.b + 0.5",
            "0.5 * c.r - 0.4542 * c.g - 0.0458 * c.b + 0.5",
        ] {
            assert!(SHADER.contains(row), "chroma row {row}");
        }
        assert!(!SHADER.contains("16.0 / 255.0"), "no limited-range offset");
    }
}
