//! The visualizer's GPU styles (Terrain, Particles, Liquid) drawn with
//! wgpu shaders inside egui's window (`viz.wgsl`). Each frame the
//! [`Frame`] callback draws the style into an off-screen image (with a depth
//! buffer: the terrain is real 3D) and copies it into egui's render pass.
//!
//! Without a usable GPU (no wgpu renderer, a software adapter such as
//! llvmpipe, a shader the driver refuses, or `LOCALBEAT_VIZ=cpu`) nothing
//! here is set up and `visualizer.rs` draws with egui's painter instead.
//! `LOCALBEAT_VIZ=gpu` uses the GPU path even on a software adapter.

use std::sync::OnceLock;

use eframe::egui;
use eframe::egui_wgpu::{self, CallbackResources, CallbackTrait, ScreenDescriptor, wgpu};

/// Rows of spectrum history the terrain shows (`TERRAIN_ROWS` in viz.wgsl).
pub const ROWS: usize = 160;
const TERRAIN_COLS: u32 = 193;
const PARTICLES: u32 = 12_000;
const WAVE: usize = 1024;
const OFF_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// Floats in the uniform block (`U` in viz.wgsl).
const UNIFORM_FLOATS: usize = 16 + 4 * 7 + 4 * 6;

/// What the GPU path found at start: the adapter's name, or why not.
static STATUS: OnceLock<Result<String, String>> = OnceLock::new();

/// Whether the GPU styles can be drawn.
pub fn available() -> bool {
    matches!(STATUS.get(), Some(Ok(_)))
}

/// For the activity log: which path the visualizer uses.
pub fn status_line() -> String {
    match STATUS.get() {
        Some(Ok(name)) => format!("Visualizer: 3D on the GPU ({name})"),
        Some(Err(why)) => format!("Visualizer: simple drawing ({why})"),
        None => "Visualizer: simple drawing".into(),
    }
}

/// Sets up the pipelines once at start (`bands` = the analyser's bands).
pub fn init(state: Option<&egui_wgpu::RenderState>, bands: usize) {
    let _ = STATUS.set(try_init(state, bands));
}

fn try_init(state: Option<&egui_wgpu::RenderState>, bands: usize) -> Result<String, String> {
    let wanted = std::env::var("LOCALBEAT_VIZ").unwrap_or_default();
    if wanted == "cpu" {
        return Err("LOCALBEAT_VIZ=cpu".into());
    }
    let state = state.ok_or("no wgpu renderer")?;
    let info = state.adapter.get_info();
    if info.device_type == wgpu::DeviceType::Cpu && wanted != "gpu" {
        return Err(format!("software rendering only: {}", info.name));
    }
    let device = &state.device;
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let res = Resources::new(device, state.target_format, bands);
    if let Some(e) = pollster::block_on(scope.pop()) {
        return Err(format!("the GPU refused the shaders: {e}"));
    }
    state.renderer.write().callback_resources.insert(res);
    Ok(format!("{} via {:?}", info.name, info.backend))
}

/// Which style a [`Frame`] draws.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Terrain,
    Particles,
    Liquid,
}

/// Everything the shaders need for one frame. Built by `visualizer.rs`.
pub struct Frame {
    pub style: Style,
    /// The image size in pixels.
    pub size: [u32; 2],
    pub uniforms: [f32; UNIFORM_FLOATS],
    /// `bands` x [`ROWS`] levels, newest row first (missing rows zero).
    pub history: Vec<f32>,
    /// The newest [`WAVE`] samples.
    pub wave: Vec<f32>,
}

/// The per-frame values, in viz.wgsl's `U` order.
pub struct Params {
    pub colours: [[f32; 3]; 7],
    pub time: f32,
    pub beat: f32,
    pub energy: f32,
    pub live: f32,
    pub travel: f32,
    pub spin: f32,
    pub row_frac: f32,
    pub rows: usize,
    pub bands: usize,
    pub tail: f32,
    pub bass: f32,
    pub mids: f32,
    /// Seconds since the last frame.
    pub dt: f32,
}

impl Frame {
    pub fn new(style: Style, size: [u32; 2], p: &Params, history: Vec<f32>, wave: Vec<f32>) -> Self {
        let size = [size[0].max(1), size[1].max(1)];
        let aspect = size[0] as f32 / size[1] as f32;
        // The terrain camera drifts sideways and dips on the beat.
        let sway = (p.time * 0.05).sin();
        let eye = [sway * 0.35, 0.95 - 0.08 * p.beat, -1.3];
        let target = [sway * 0.12, 0.1, 4.0];
        let view_proj = mul(perspective(50f32.to_radians(), aspect, 0.05, 50.0), look_at(eye, target, [0.0, 1.0, 0.0]));
        // Where the far distance lands on screen: the horizon for the sky.
        let far = transform(&view_proj, [0.0, 0.0, 200.0, 1.0]);
        let horizon = if far[3].abs() > 1e-6 { far[1] / far[3] } else { 0.2 };
        let mut u = [0.0f32; UNIFORM_FLOATS];
        u[..16].copy_from_slice(&view_proj);
        for (i, c) in p.colours.iter().enumerate() {
            u[16 + 4 * i..16 + 4 * i + 3].copy_from_slice(c);
            u[16 + 4 * i + 3] = 1.0;
        }
        let style_n = match style {
            Style::Terrain => 0.0,
            Style::Particles => 1.0,
            Style::Liquid => 2.0,
        };
        let rest = [
            [p.time, p.beat, p.energy, p.live],
            [aspect, p.travel, p.spin, p.row_frac],
            [p.rows as f32, p.bands as f32, horizon, p.tail],
            [size[0] as f32, size[1] as f32, 0.0, p.bass],
            [style_n, p.mids, eye[0], eye[1]],
            [eye[2], 0.7 * (1.0 + 0.2 * p.beat), p.dt, 0.0],
        ];
        for (i, v) in rest.iter().enumerate() {
            u[44 + 4 * i..48 + 4 * i].copy_from_slice(v);
        }
        Frame { style, size, uniforms: u, history, wave }
    }
}

/// The GPU objects, kept in egui's renderer.
struct Resources {
    uniform: wgpu::Buffer,
    history: wgpu::Texture,
    wave: wgpu::Texture,
    bands: usize,
    common: wgpu::BindGroup,
    image_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    sky: wgpu::RenderPipeline,
    terrain: wgpu::RenderPipeline,
    particles: wgpu::RenderPipeline,
    liquid: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    srgb_target: bool,
    targets: Option<Targets>,
    /// Which of the two images the last frame drew into.
    current: usize,
}

/// Two off-screen images (the liquid reads one while drawing the other) and
/// a depth buffer, at the size last asked for.
struct Targets {
    size: [u32; 2],
    views: [wgpu::TextureView; 2],
    /// Bind group reading image k.
    reads: [wgpu::BindGroup; 2],
    depth: wgpu::TextureView,
}

impl Resources {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat, bands: usize) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("visualizer"),
            source: wgpu::ShaderSource::Wgsl(include_str!("viz.wgsl").into()),
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("visualizer uniforms"),
            size: (UNIFORM_FLOATS * 4) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let data_texture = |label, w: usize, h: usize| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let history = data_texture("visualizer history", bands, ROWS);
        let wave = data_texture("visualizer wave", WAVE, 1);
        let vf = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
        let data_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: vf,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let common_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("visualizer common"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: vf,
                    ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
                    count: None,
                },
                data_entry(1),
                data_entry(2),
            ],
        });
        let image_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("visualizer image"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let common = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("visualizer common"),
            layout: &common_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&history.create_view(&Default::default())) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&wave.create_view(&Default::default())) },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("visualizer"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("visualizer"),
            bind_group_layouts: &[Some(&common_layout), Some(&image_layout)],
            immediate_size: 0,
        });
        let additive = wgpu::BlendState {
            color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
            alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        };
        // depth: Some(write + test) for the terrain; None = drawn over everything.
        let pipeline = |label, vs, fs, format, blend: Option<wgpu::BlendState>, depth: Option<bool>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                vertex: wgpu::VertexState { module: &shader, entry_point: Some(vs), compilation_options: Default::default(), buffers: &[] },
                primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleList, ..Default::default() },
                depth_stencil: depth.map(|test| wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(test),
                    depth_compare: Some(if test { wgpu::CompareFunction::Less } else { wgpu::CompareFunction::Always }),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState { format, blend, write_mask: wgpu::ColorWrites::ALL })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Resources {
            sky: pipeline("visualizer sky", "vs_full", "fs_sky", OFF_FORMAT, None, Some(false)),
            terrain: pipeline("visualizer terrain", "vs_terrain", "fs_terrain", OFF_FORMAT, None, Some(true)),
            particles: pipeline("visualizer particles", "vs_particles", "fs_particles", OFF_FORMAT, Some(additive), Some(false)),
            liquid: pipeline("visualizer liquid", "vs_full", "fs_liquid", OFF_FORMAT, None, Some(false)),
            // egui's own pass: no depth, one sample (eframe's defaults).
            composite: pipeline("visualizer composite", "vs_full", "fs_composite", target_format, None, None),
            srgb_target: target_format.is_srgb(),
            uniform,
            history,
            wave,
            bands,
            common,
            image_layout,
            sampler,
            targets: None,
            current: 0,
        }
    }

    /// The two images and the depth buffer at `size` (made again on a resize,
    /// which also clears the liquid's trails).
    fn targets(&mut self, device: &wgpu::Device, size: [u32; 2]) -> &Targets {
        if self.targets.as_ref().is_none_or(|t| t.size != size) {
            let texture = |label, format, usage| {
                device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some(label),
                        size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            };
            let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
            let views = [texture("visualizer image 0", OFF_FORMAT, usage), texture("visualizer image 1", OFF_FORMAT, usage)];
            let read = |view: &wgpu::TextureView| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("visualizer image"),
                    layout: &self.image_layout,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                        wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    ],
                })
            };
            let reads = [read(&views[0]), read(&views[1])];
            let depth = texture("visualizer depth", DEPTH_FORMAT, wgpu::TextureUsages::RENDER_ATTACHMENT);
            self.targets = Some(Targets { size, views, reads, depth });
        }
        self.targets.as_ref().expect("made above")
    }
}

fn bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_ne_bytes()).collect()
}

fn write_data(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[f32], w: usize, h: usize) {
    let mut padded = vec![0.0f32; w * h];
    let n = data.len().min(padded.len());
    padded[..n].copy_from_slice(&data[..n]);
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &bytes(&padded),
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w as u32 * 4), rows_per_image: Some(h as u32) },
        wgpu::Extent3d { width: w as u32, height: h as u32, depth_or_array_layers: 1 },
    );
}

impl CallbackTrait for Frame {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = resources.get_mut::<Resources>() else { return Vec::new() };
        let mut u = self.uniforms;
        u[16 + 28 + 12 + 2] = if res.srgb_target { 1.0 } else { 0.0 };
        queue.write_buffer(&res.uniform, 0, &bytes(&u));
        write_data(queue, &res.history, &self.history, res.bands, ROWS);
        write_data(queue, &res.wave, &self.wave, WAVE, 1);
        // The liquid draws into the other image, reading the last one.
        let (draw, read) = match self.style {
            Style::Liquid => (1 - res.current, res.current),
            _ => (0, 1),
        };
        res.targets(device, self.size);
        let res = &mut *res;
        let t = res.targets.as_ref().expect("made above");
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("visualizer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &t.views[draw],
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &t.depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Discard }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &res.common, &[]);
            pass.set_bind_group(1, &t.reads[read], &[]);
            match self.style {
                Style::Terrain => {
                    pass.set_pipeline(&res.sky);
                    pass.draw(0..3, 0..1);
                    pass.set_pipeline(&res.terrain);
                    pass.draw(0..(TERRAIN_COLS - 1) * (ROWS as u32 - 1) * 6, 0..1);
                }
                Style::Particles => {
                    pass.set_pipeline(&res.sky);
                    pass.draw(0..3, 0..1);
                    pass.set_pipeline(&res.particles);
                    pass.draw(0..6, 0..PARTICLES);
                }
                Style::Liquid => {
                    pass.set_pipeline(&res.liquid);
                    pass.draw(0..3, 0..1);
                }
            }
        }
        res.current = draw;
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, pass: &mut wgpu::RenderPass<'static>, resources: &CallbackResources) {
        let Some(res) = resources.get::<Resources>() else { return };
        let Some(t) = &res.targets else { return };
        pass.set_pipeline(&res.composite);
        pass.set_bind_group(0, &res.common, &[]);
        pass.set_bind_group(1, &t.reads[res.current], &[]);
        pass.draw(0..3, 0..1);
    }
}

// ---------------------------------------------------------------- matrices
// Column-major 4x4 (as WGSL reads them), right-handed, depth 0..1.

type Mat = [f32; 16];

fn perspective(fovy: f32, aspect: f32, near: f32, far: f32) -> Mat {
    let f = 1.0 / (fovy / 2.0).tan();
    let mut m = [0.0; 16];
    m[0] = f / aspect;
    m[5] = f;
    m[10] = far / (near - far);
    m[11] = -1.0;
    m[14] = near * far / (near - far);
    m
}

fn look_at(eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> Mat {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = |a: [f32; 3], b: [f32; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let norm = |a: [f32; 3]| {
        let l = dot(a, a).sqrt().max(1e-6);
        [a[0] / l, a[1] / l, a[2] / l]
    };
    let f = norm(sub(target, eye));
    let s = norm(cross(f, up));
    let u = cross(s, f);
    [s[0], u[0], -f[0], 0.0, s[1], u[1], -f[1], 0.0, s[2], u[2], -f[2], 0.0, -dot(s, eye), -dot(u, eye), dot(f, eye), 1.0]
}

fn mul(a: Mat, b: Mat) -> Mat {
    let mut m = [0.0; 16];
    for c in 0..4 {
        for r in 0..4 {
            m[c * 4 + r] = (0..4).map(|k| a[k * 4 + r] * b[c * 4 + k]).sum();
        }
    }
    m
}

fn transform(m: &Mat, v: [f32; 4]) -> [f32; 4] {
    let mut o = [0.0; 4];
    for (r, x) in o.iter_mut().enumerate() {
        *x = (0..4).map(|k| m[k * 4 + r] * v[k]).sum();
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_camera_sees_the_terrain() {
        let vp = mul(perspective(50f32.to_radians(), 1.6, 0.05, 50.0), look_at([0.0, 0.95, -1.3], [0.0, 0.1, 4.0], [0.0, 1.0, 0.0]));
        let ndc = |p: [f32; 3]| {
            let c = transform(&vp, [p[0], p[1], p[2], 1.0]);
            [c[0] / c[3], c[1] / c[3], c[2] / c[3]]
        };
        // The middle of the ground ahead is on screen, in front of the camera.
        let mid = ndc([0.0, 0.0, 3.0]);
        assert!(mid[0].abs() < 0.01 && mid[1].abs() < 1.0 && (0.0..1.0).contains(&mid[2]), "{mid:?}");
        // Nearer ground is lower on screen, a hill is higher than its foot.
        assert!(ndc([0.0, 0.0, 0.5])[1] < mid[1]);
        assert!(ndc([0.0, 0.8, 3.0])[1] > mid[1]);
        // The horizon is above the far ground.
        assert!(ndc([0.0, 0.0, 200.0])[1] > ndc([0.0, 0.0, 7.0])[1]);
    }

    #[test]
    fn uniforms_fill_the_block() {
        let p = Params {
            colours: [[0.1, 0.2, 0.3]; 7],
            time: 1.0,
            beat: 0.5,
            energy: 0.2,
            live: 1.0,
            travel: 0.0,
            spin: 0.0,
            row_frac: 0.25,
            rows: 10,
            bands: 48,
            tail: 0.1,
            bass: 0.3,
            mids: 0.4,
            dt: 1.0 / 60.0,
        };
        let f = Frame::new(Style::Terrain, [800, 400], &p, vec![], vec![]);
        // The last vec4 (f): eye z, height scale.
        assert_eq!(f.uniforms[UNIFORM_FLOATS - 4], -1.3);
        assert!((f.uniforms[UNIFORM_FLOATS - 3] - 0.77).abs() < 1e-6);
        // b.x = aspect.
        assert_eq!(f.uniforms[48], 2.0);
    }
}
