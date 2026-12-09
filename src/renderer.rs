use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use fontdue::{Font, FontSettings};
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::terminal::{Terminal, resolve_color};

pub const DEFAULT_BG: [f32; 4] = [0.070, 0.070, 0.105, 1.0]; // #12121b
pub const DEFAULT_FG: [f32; 4] = [0.804, 0.839, 0.957, 1.0]; // #cdd6f4
const SELECTION_BG: [f32; 4] = [0.270, 0.278, 0.353, 0.85];
const CURSOR_COLOR: [f32; 4] = [0.960, 0.878, 0.863, 0.90];
const PAD_X: f32 = 8.0;
const PAD_Y: f32 = 8.0;
const ATLAS_SIZE: u32 = 1024;

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Uniforms {
    screen_size: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct QuadInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
    mode: u32,
    _pad: [u32; 3],
}

#[derive(Clone, Copy)]
struct GlyphEntry {
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    width: f32,
    height: f32,
    xmin: f32,
    ymin: f32,
}

struct GlyphAtlas {
    texture: wgpu::Texture,
    next_x: u32,
    next_y: u32,
    row_height: u32,
    entries: HashMap<char, GlyphEntry>,
}

impl GlyphAtlas {
    fn new(device: &wgpu::Device) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph_atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self {
            texture,
            next_x: 1,
            next_y: 1,
            row_height: 0,
            entries: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.next_x = 1;
        self.next_y = 1;
        self.row_height = 0;
        self.entries.clear();
    }

    fn get_or_insert(
        &mut self,
        queue: &wgpu::Queue,
        font: &Font,
        font_size: f32,
        ch: char,
    ) -> GlyphEntry {
        if let Some(&entry) = self.entries.get(&ch) {
            return entry;
        }

        let (metrics, bitmap) = font.rasterize(ch, font_size);
        let w = metrics.width as u32;
        let h = metrics.height as u32;

        if w == 0 || h == 0 {
            let empty = GlyphEntry {
                uv_min: [0.0, 0.0],
                uv_max: [0.0, 0.0],
                width: 0.0,
                height: 0.0,
                xmin: 0.0,
                ymin: 0.0,
            };
            self.entries.insert(ch, empty);
            return empty;
        }

        if self.next_x + w + 1 > ATLAS_SIZE {
            self.next_x = 1;
            self.next_y += self.row_height + 1;
            self.row_height = 0;
        }

        if self.next_y + h + 1 > ATLAS_SIZE {
            // Atlas full: reset and reuse.
            self.clear();
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: self.next_x,
                    y: self.next_y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &bitmap,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        let inv = 1.0 / ATLAS_SIZE as f32;
        let entry = GlyphEntry {
            uv_min: [self.next_x as f32 * inv, self.next_y as f32 * inv],
            uv_max: [(self.next_x + w) as f32 * inv, (self.next_y + h) as f32 * inv],
            width: w as f32,
            height: h as f32,
            xmin: metrics.xmin as f32,
            ymin: metrics.ymin as f32,
        };

        self.next_x += w + 1;
        self.row_height = self.row_height.max(h);
        self.entries.insert(ch, entry);
        entry
    }
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    atlas: GlyphAtlas,
    font: Font,
    pub font_size: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("create_surface failed: {e}"))?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| "No suitable GPU adapter found".to_string())?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("eithne_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: Default::default(),
            },
            None,
        ))
        .map_err(|e| format!("request_device failed: {e}"))?;

        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| "Surface unsupported by adapter".to_string())?;
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device, &config);

        let font = load_system_font()?;
        let font_size = (15.0 * scale).round().max(10.0);
        let (cell_w, cell_h, baseline) = measure_cell(&font, font_size);

        let atlas = GlyphAtlas::new(&device);
        let atlas_view = atlas
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniforms = Uniforms {
            screen_size: [config.width as f32, config.height as f32],
            _pad: [0.0; 2],
        };
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("eithne_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("eithne_bg"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("eithne_shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("eithne_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 8,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 24,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 4,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 48,
                    shader_location: 5,
                    format: wgpu::VertexFormat::Uint32,
                },
            ],
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("eithne_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[instance_layout],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let instance_capacity = 8192;
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: (instance_capacity * std::mem::size_of::<QuadInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            uniform_buffer,
            bind_group,
            instance_buffer,
            instance_capacity,
            atlas,
            font,
            font_size,
            cell_w,
            cell_h,
            baseline,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        let uniforms = Uniforms {
            screen_size: [width as f32, height as f32],
            _pad: [0.0; 2],
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    }

    pub fn grid_dimensions(&self, width: u32, height: u32) -> (u16, u16) {
        let usable_w = (width as f32 - PAD_X * 2.0).max(self.cell_w);
        let usable_h = (height as f32 - PAD_Y * 2.0).max(self.cell_h);
        let cols = (usable_w / self.cell_w).floor().max(2.0) as u16;
        let rows = (usable_h / self.cell_h).floor().max(2.0) as u16;
        (cols, rows)
    }

    pub fn pixel_to_cell(&self, x: f32, y: f32, cols: usize, rows: usize) -> (usize, usize) {
        let c = ((x - PAD_X) / self.cell_w).floor().max(0.0) as usize;
        let r = ((y - PAD_Y) / self.cell_h).floor().max(0.0) as usize;
        (c.min(cols.saturating_sub(1)), r.min(rows.saturating_sub(1)))
    }

    pub fn render(&mut self, term: &Terminal) {
        let mut instances = Vec::with_capacity(term.cols * term.rows * 2);

        // Pass 1: Cell backgrounds & selection highlights.
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = PAD_Y + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                let x = PAD_X + c as f32 * self.cell_w;

                let mut fg = resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG);
                let mut bg = resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG);
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }

                let selected = term.selection.is_some_and(|s| s.contains(c, r));
                if selected {
                    bg = SELECTION_BG;
                }

                if bg != DEFAULT_BG || selected {
                    instances.push(QuadInstance {
                        pos: [x, y],
                        size: [self.cell_w, self.cell_h],
                        uv_min: [0.0, 0.0],
                        uv_max: [0.0, 0.0],
                        color: bg,
                        mode: 0,
                        _pad: [0; 3],
                    });
                }

                if cell.attrs.underline {
                    instances.push(QuadInstance {
                        pos: [x, y + self.cell_h - 2.0],
                        size: [self.cell_w, 1.5],
                        uv_min: [0.0, 0.0],
                        uv_max: [0.0, 0.0],
                        color: fg,
                        mode: 0,
                        _pad: [0; 3],
                    });
                }
            }
        }

        // Cursor (only when viewing bottom of scrollback).
        if term.cursor_visible && term.scroll_offset == 0 {
            let cx = PAD_X + term.cursor_x as f32 * self.cell_w;
            let cy = PAD_Y + term.cursor_y as f32 * self.cell_h;
            instances.push(QuadInstance {
                pos: [cx, cy],
                size: [self.cell_w.max(2.0), self.cell_h],
                uv_min: [0.0, 0.0],
                uv_max: [0.0, 0.0],
                color: CURSOR_COLOR,
                mode: 0,
                _pad: [0; 3],
            });
        }

        // Pass 2: Glyphs.
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = PAD_Y + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                if cell.ch == ' ' || cell.ch == '\0' {
                    continue;
                }
                let x = PAD_X + c as f32 * self.cell_w;

                let mut fg = resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG);
                let mut bg = resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG);
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.attrs.dim {
                    fg[3] *= 0.65;
                }

                let is_cursor_cell =
                    term.cursor_visible && term.scroll_offset == 0 && r == term.cursor_y && c == term.cursor_x;
                if is_cursor_cell {
                    fg = DEFAULT_BG;
                }

                let glyph = self
                    .atlas
                    .get_or_insert(&self.queue, &self.font, self.font_size, cell.ch);
                if glyph.width == 0.0 || glyph.height == 0.0 {
                    continue;
                }

                let gx = (x + glyph.xmin).round();
                let gy = (y + self.baseline - glyph.ymin - glyph.height).round();

                instances.push(QuadInstance {
                    pos: [gx, gy],
                    size: [glyph.width, glyph.height],
                    uv_min: glyph.uv_min,
                    uv_max: glyph.uv_max,
                    color: fg,
                    mode: 1,
                    _pad: [0; 3],
                });
            }
        }

        if instances.len() > self.instance_capacity {
            self.instance_capacity = instances.len().next_power_of_two();
            self.instance_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instances"),
                size: (self.instance_capacity * std::mem::size_of::<QuadInstance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !instances.is_empty() {
            self.queue
                .write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(&instances));
        }

        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            Err(_) => return,
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("eithne_encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("eithne_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: DEFAULT_BG[0] as f64,
                            g: DEFAULT_BG[1] as f64,
                            b: DEFAULT_BG[2] as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            if !instances.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
                pass.draw(0..6, 0..instances.len() as u32);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        frame.present();
    }
}

fn measure_cell(font: &Font, font_size: f32) -> (f32, f32, f32) {
    let m = font.metrics('M', font_size);
    let cell_w = m.advance_width.ceil().max(6.0);
    if let Some(lm) = font.horizontal_line_metrics(font_size) {
        let cell_h = (lm.ascent - lm.descent + lm.line_gap).ceil().max(10.0);
        let baseline = lm.ascent.ceil();
        (cell_w, cell_h, baseline)
    } else {
        let cell_h = (font_size * 1.25).ceil();
        (cell_w, cell_h, (font_size * 0.9).ceil())
    }
}

fn load_system_font() -> Result<Font, String> {
    let candidates = [
        r"C:\Windows\Fonts\CascadiaMono.ttf",
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\lucon.ttf",
        r"C:\Windows\Fonts\cour.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Ok(font);
            }
        }
    }
    Err("Could not load any monospace font from C:\\Windows\\Fonts".to_string())
}

const SHADER_WGSL: &str = r#"
struct Uniforms {
    screen_size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_samp: sampler;

struct Instance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv_min: vec2<f32>,
    @location(3) uv_max: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) mode: u32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) mode: u32,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: Instance) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let corner = corners[vid];
    let px = inst.pos + corner * inst.size;
    let ndc = vec2<f32>(
        (px.x / uniforms.screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / uniforms.screen_size.y) * 2.0,
    );

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv_min, inst.uv_max, corner);
    out.color = inst.color;
    out.mode = inst.mode;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if (in.mode == 0u) {
        return in.color;
    }
    let alpha = textureSample(atlas_tex, atlas_samp, in.uv).r;
    return vec4<f32>(in.color.rgb, in.color.a * alpha);
}
"#;
