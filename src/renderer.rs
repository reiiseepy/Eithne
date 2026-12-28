use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use fontdue::{Font, FontSettings};
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::terminal::{Terminal, resolve_color};

/// sRGB → linear (the swapchain is *Srgb; shader outputs are linear, so
/// colours fed from Rust must be converted once, here, or they render
/// washed out — spec §7). Applied to every colour this file hands to the
/// GPU: cell fg/bg, cursor, selection, and header/tab text.
fn lin4(c: [f32; 4]) -> [f32; 4] {
    [c[0].powf(2.2), c[1].powf(2.2), c[2].powf(2.2), c[3]]
}

pub const DEFAULT_BG: [f32; 4] = [0.110, 0.176, 0.247, 1.0]; // #1C2D3F (Night Teal, matches mesh left)
pub const DEFAULT_FG: [f32; 4] = [0.961, 0.969, 0.980, 1.0]; // #F5F7FA (Snow)
const SELECTION_BG: [f32; 4] = [0.333, 0.412, 0.471, 0.70]; // Slate #556978 @70%
const CURSOR_COLOR: [f32; 4] = [0.961, 0.969, 0.980, 0.95]; // Snow #F5F7FA underline bar

/// Logical-pixel layout constants (multiplied by `scale` everywhere so
/// rendering and hit-testing match 1:1 across all Windows DPI settings).
pub const CARD_MARGIN: f32 = 0.0;
const HEADER_H_L: f32 = 50.0;
const TAB_H_L: f32 = 30.0;
const TAB_W_L: f32 = 166.0;
const TAB_GAP_L: f32 = 8.0;
const TAB_NEW_W_L: f32 = 28.0;
const CONTENT_INSET_L: f32 = 22.0;
const TAB_START_X_L: f32 = 168.0;
const PAD_X_L: f32 = 28.0;
const PAD_TOP_L: f32 = HEADER_H_L + 22.0;
const PAD_BOTTOM_L: f32 = 18.0;
const ATLAS_SIZE: u32 = 1024;

pub fn header_height(scale: f32) -> f32 {
    HEADER_H_L * scale
}

/// Caption buttons in the header (top-right, matching Figma).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeButton {
    Minimize,
    ToggleMaximize,
    Close,
}

pub fn chrome_button_centers(width: f32, _maximized: bool, scale: f32) -> [(f32, f32); 3] {
    let cy = header_height(scale) * 0.5;
    let close_x = width - 44.0 * scale;
    [
        (close_x - 60.0 * scale, cy),
        (close_x - 30.0 * scale, cy),
        (close_x, cy),
    ]
}

pub fn chrome_button_at(
    width: f32,
    maximized: bool,
    scale: f32,
    x: f32,
    y: f32,
) -> Option<ChromeButton> {
    let [min, max, close] = chrome_button_centers(width, maximized, scale);
    let r = 14.0 * scale;
    let hit = |c: (f32, f32)| (x - c.0).hypot(y - c.1) <= r;
    if hit(close) {
        Some(ChromeButton::Close)
    } else if hit(max) {
        Some(ChromeButton::ToggleMaximize)
    } else if hit(min) {
        Some(ChromeButton::Minimize)
    } else {
        None
    }
}

pub fn is_title_drag_zone(width: f32, maximized: bool, scale: f32, x: f32, y: f32) -> bool {
    y <= header_height(scale) && chrome_button_at(width, maximized, scale, x, y).is_none()
}

/// Hit areas in the tab bar (centres must match `fs_bg` in GLASS_WGSL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabHit {
    Tab(usize),
    Close(usize),
    New,
}

pub fn tab_bar_y(_maximized: bool, scale: f32) -> f32 {
    (HEADER_H_L - TAB_H_L) * 0.5 * scale
}

pub fn tab_group_x(scale: f32) -> f32 {
    TAB_START_X_L * scale
}

pub fn tab_hit(
    _width: f32,
    maximized: bool,
    scale: f32,
    tab_count: usize,
    x: f32,
    y: f32,
) -> Option<TabHit> {
    let y0 = tab_bar_y(maximized, scale);
    let tab_h = TAB_H_L * scale;
    if y < y0 || y > y0 + tab_h {
        return None;
    }
    let start_x = tab_group_x(scale);
    let tab_w = TAB_W_L * scale;
    let tab_gap = TAB_GAP_L * scale;
    let close_zone = 26.0 * scale;
    for i in 0..tab_count {
        let tx = start_x + i as f32 * (tab_w + tab_gap);
        if x >= tx && x <= tx + tab_w {
            if x >= tx + tab_w - close_zone {
                return Some(TabHit::Close(i));
            }
            return Some(TabHit::Tab(i));
        }
    }
    let new_x = start_x + tab_count as f32 * (tab_w + tab_gap);
    let new_w = TAB_NEW_W_L * scale;
    if x >= new_x && x <= new_x + new_w {
        return Some(TabHit::New);
    }
    None
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Uniforms {
    screen_size: [f32; 2],
    mouse_pos: [f32; 2],
    flags: [f32; 4],   // [maximised, active_tab, tab_count, scale]
    layout_a: [f32; 4], // [card_margin, header_h, tab_h, tab_w]
    layout_b: [f32; 4], // [tab_gap, content_inset, tab_start_x, tab_new_w]
    layout_c: [f32; 4], // [pad_bottom, close_right_off, acrylic, unused]
}

/// The single source of layout truth: everything the background shader
/// needs, scaled by `scale` to match physical pixels.
fn layout_uniforms(scale: f32, acrylic: bool) -> ([f32; 4], [f32; 4], [f32; 4]) {
    (
        [CARD_MARGIN, HEADER_H_L * scale, TAB_H_L * scale, TAB_W_L * scale],
        [
            TAB_GAP_L * scale,
            CONTENT_INSET_L * scale,
            TAB_START_X_L * scale,
            TAB_NEW_W_L * scale,
        ],
        [
            PAD_BOTTOM_L * scale,
            44.0 * scale,
            if acrylic { 1.0 } else { 0.0 },
            0.0,
        ],
    )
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
    advance: f32,
}

struct GlyphAtlas {
    texture: wgpu::Texture,
    next_x: u32,
    next_y: u32,
    row_height: u32,
    entries: HashMap<(u8, char), GlyphEntry>,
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
        font_id: u8,
        font: &Font,
        font_size: f32,
        ch: char,
    ) -> GlyphEntry {
        if let Some(&entry) = self.entries.get(&(font_id, ch)) {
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
                advance: metrics.advance_width,
            };
            self.entries.insert((font_id, ch), empty);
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
            advance: metrics.advance_width,
        };

        self.next_x += w + 1;
        self.row_height = self.row_height.max(h);
        self.entries.insert((font_id, ch), entry);
        entry
    }
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bg_pipeline: wgpu::RenderPipeline,
    bg_bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    atlas: GlyphAtlas,
    font: Font,
    ui_font: Font,
    pub font_size: f32,
    pub ui_font_size: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
    pub ui_cap_h: f32,
    pub scale: f32,
    /// Offscreen target + staging buffer for layered presentation.
    offscreen: Option<wgpu::Texture>,
    staging: Option<wgpu::Buffer>,
    /// Per-pixel-alpha layered presenter bound to the HWND.
    presenter: Option<crate::layered::LayeredPresenter>,
    mode: PresentMode,
    /// True when rendering premultiplied alpha for layered presentation
    /// (vs. the opaque fallback path).
    pub acrylic: bool,
}

/// Presentation mode. DirectComposition (real DWM acrylic blur) is
/// unavailable on this machine — `DCompositionCreateDevice2` returns
/// E_NOINTERFACE on Win11 preview builds — so transparency comes from the
/// layered-window presenter instead: live see-through over the desktop
/// (sharp, no DWM blur) with the tint baked into the shader. Any failure
/// falls back to the opaque HWND surface with the procedural scene.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PresentMode {
    /// Offscreen render + UpdateLayeredWindow (true per-pixel alpha).
    Layered,
    /// Plain wgpu surface, opaque procedural scene.
    Opaque,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..Default::default()
        });

        // Transparency route (opt-in): wgpu surfaces are opaque-only on
        // Windows, so layered presentation renders offscreen and presents
        // via UpdateLayeredWindow. This proved unreliable on the target
        // machine (blank/white window), so it is now disabled by default;
        // set EITHNE_LAYERED=1 to experiment. The default path is the
        // proven opaque HWND surface + procedural scene.
        let no_acrylic = std::env::var_os("EITHNE_NO_ACRYLIC").is_some()
            || std::env::var_os("EITHNE_LAYERED").is_none();
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("create_surface failed: {e}"))?;
        let _acrylic = false; // decided after device creation (below)

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|e| format!("request_adapter failed: {e}"))?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("eithne_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: Default::default(),
                trace: wgpu::Trace::Off,
            },
        ))
        .map_err(|e| format!("request_device failed: {e}"))?;

        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| "Surface unsupported by adapter".to_string())?;
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device, &config);

        // Decide presentation mode now that we have a device: layered
        // (offscreen + UpdateLayeredWindow) unless disabled or it fails.
        let (mode, acrylic, presenter) = if no_acrylic {
            (PresentMode::Opaque, false, None)
        } else {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let hwnd = match window.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => 0,
                },
                Err(_) => 0,
            };
            match crate::layered::LayeredPresenter::new(hwnd) {
                Some(p) => {
                    crate::layered::set_acrylic(hwnd);
                    (PresentMode::Layered, true, Some(p))
                }
                None => (PresentMode::Opaque, false, None),
            }
        };
        let offscreen = (mode == PresentMode::Layered).then(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("eithne_offscreen"),
                size: wgpu::Extent3d {
                    width: config.width.max(1),
                    height: config.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let staging = (mode == PresentMode::Layered).then(|| {
            let pitch = ((config.width.max(1) as usize * 4 + 255) & !255) as u64;
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("eithne_staging"),
                size: pitch * config.height.max(1) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });

        let font = load_system_font()?;
        let ui_font = load_ui_font(&font);
        let font_size = (15.0 * scale).round().max(10.0);
        let ui_font_size = (13.0 * scale).round().max(9.0);
        let (cell_w, cell_h, baseline) = measure_cell(&font, font_size);
        let ui_cap_h = measure_cap_height(&ui_font, ui_font_size);

        let atlas = GlyphAtlas::new(&device);
        let atlas_view = atlas
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let (layout_a, layout_b, layout_c) = layout_uniforms(scale, acrylic);
        let uniforms = Uniforms {
            screen_size: [config.width as f32, config.height as f32],
            mouse_pos: [-100.0, -100.0],
            flags: [0.0, 0.0, 1.0, scale],
            layout_a,
            layout_b,
            layout_c,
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
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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
                    // Premultiplied (acrylic) or straight (opaque fallback):
                    // shaders premultiply when acrylic is on (uniform flag).
                    blend: Some(if acrylic {
                        wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
                    } else {
                        wgpu::BlendState::ALPHA_BLENDING
                    }),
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

        // Background pass: full-screen Winter mesh gradient + floating card
        // (see GLASS_WGSL). Reuses the same uniform buffer.
        let bg_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("eithne_bg_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bg_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("eithne_bg_bind_group"),
            layout: &bg_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });
        let bg_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("eithne_glass_shader"),
            source: wgpu::ShaderSource::Wgsl(GLASS_WGSL.into()),
        });
        let bg_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("eithne_bg_pipeline_layout"),
                bind_group_layouts: &[&bg_layout],
                push_constant_ranges: &[],
            });
        let bg_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("eithne_bg_pipeline"),
            layout: Some(&bg_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &bg_shader,
                entry_point: Some("vs_bg"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &bg_shader,
                entry_point: Some("fs_bg"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    // Background pass composites internally (over()), so in
                    // acrylic mode it must REPLACE; fallback blends over
                    // the taupe clear colour.
                    blend: Some(if acrylic {
                        wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::Zero,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::Zero,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }
                    } else {
                        wgpu::BlendState::ALPHA_BLENDING
                    }),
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
            bg_pipeline,
            bg_bind_group,
            uniform_buffer,
            bind_group,
            instance_buffer,
            instance_capacity,
            atlas,
            font,
            ui_font,
            font_size,
            ui_font_size,
            cell_w,
            cell_h,
            baseline,
            ui_cap_h,
            scale,
            offscreen,
            staging,
            presenter,
            mode,
            acrylic,
        })
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
        self.font_size = (15.0 * scale).round().max(10.0);
        self.ui_font_size = (13.0 * scale).round().max(9.0);
        let (cell_w, cell_h, baseline) = measure_cell(&self.font, self.font_size);
        let ui_cap_h = measure_cap_height(&self.ui_font, self.ui_font_size);
        self.cell_w = cell_w;
        self.cell_h = cell_h;
        self.baseline = baseline;
        self.ui_cap_h = ui_cap_h;
        self.atlas.clear();
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        if self.mode == PresentMode::Layered {
            self.offscreen = Some(self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("eithne_offscreen"),
                size: wgpu::Extent3d {
                    width: width.max(1),
                    height: height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            }));
            let pitch = ((width.max(1) as usize * 4 + 255) & !255) as u64;
            self.staging = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("eithne_staging"),
                size: pitch * height.max(1) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let (layout_a, layout_b, layout_c) = layout_uniforms(self.scale, self.acrylic);
        let uniforms = Uniforms {
            screen_size: [width as f32, height as f32],
            mouse_pos: [-100.0, -100.0],
            flags: [0.0, 0.0, 1.0, self.scale],
            layout_a,
            layout_b,
            layout_c,
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    }

    pub fn grid_dimensions(&self, width: u32, height: u32) -> (u16, u16) {
        let pad_x = PAD_X_L * self.scale;
        let pad_top = PAD_TOP_L * self.scale;
        let pad_bottom = PAD_BOTTOM_L * self.scale;
        let usable_w = (width as f32 - pad_x * 2.0).max(self.cell_w);
        let usable_h = (height as f32 - pad_top - pad_bottom).max(self.cell_h);
        let cols = (usable_w / self.cell_w).floor().max(2.0) as u16;
        let rows = (usable_h / self.cell_h).floor().max(2.0) as u16;
        (cols, rows)
    }

    pub fn pixel_to_cell(&self, x: f32, y: f32, cols: usize, rows: usize) -> (usize, usize) {
        let pad_x = PAD_X_L * self.scale;
        let pad_top = PAD_TOP_L * self.scale;
        let c = ((x - pad_x) / self.cell_w).floor().max(0.0) as usize;
        let r = ((y - pad_top) / self.cell_h).floor().max(0.0) as usize;
        (c.min(cols.saturating_sub(1)), r.min(rows.saturating_sub(1)))
    }

    pub fn render(
        &mut self,
        term: &Terminal,
        mouse_pos: [f32; 2],
        maximized: bool,
        tab_labels: &[String],
        active_tab: usize,
    ) {
        // Per-frame uniforms for the glass background (card + tab state).
        let (layout_a, layout_b, layout_c) = layout_uniforms(self.scale, self.acrylic);
        self.queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&Uniforms {
                screen_size: [self.config.width as f32, self.config.height as f32],
                mouse_pos,
                flags: [
                    if maximized { 1.0 } else { 0.0 },
                    active_tab as f32,
                    tab_labels.len() as f32,
                    self.scale,
                ],
                layout_a,
                layout_b,
                layout_c,
            }),
        );

        let pad_x = PAD_X_L * self.scale;
        let pad_top = PAD_TOP_L * self.scale;
        let mut instances = Vec::with_capacity(term.cols * term.rows * 2);

        // Pass 1: Cell backgrounds & selection highlights.
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = pad_top + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                let x = pad_x + c as f32 * self.cell_w;

                let mut fg = lin4(resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG));
                let mut bg = lin4(resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG));
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }

                let selected = term.selection.is_some_and(|s| s.contains(c, r));
                if selected {
                    bg = lin4(SELECTION_BG);
                }

                if bg != lin4(DEFAULT_BG) || selected {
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
                        pos: [x, y + self.cell_h - (2.0 * self.scale).max(1.5)],
                        size: [self.cell_w, (1.5 * self.scale).max(1.0)],
                        uv_min: [0.0, 0.0],
                        uv_max: [0.0, 0.0],
                        color: fg,
                        mode: 0,
                        _pad: [0; 3],
                    });
                }
            }
        }

        // Underline bar cursor (Figma reference: crisp 2px horizontal bar).
        if term.cursor_visible && term.scroll_offset == 0 {
            let cx = pad_x + term.cursor_x as f32 * self.cell_w;
            let bar_h = (2.0 * self.scale).max(2.0);
            let cy = pad_top + term.cursor_y as f32 * self.cell_h + self.cell_h - bar_h - 1.0;
            instances.push(QuadInstance {
                pos: [cx, cy],
                size: [self.cell_w.max(6.0), bar_h],
                uv_min: [0.0, 0.0],
                uv_max: [0.0, 0.0],
                color: lin4(CURSOR_COLOR),
                mode: 0,
                _pad: [0; 3],
            });
        }

        // Pass 2: Terminal glyphs (monospace).
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = pad_top + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                if cell.ch == ' ' || cell.ch == '\0' {
                    continue;
                }
                let x = pad_x + c as f32 * self.cell_w;

                let mut fg = lin4(resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG));
                let mut bg = lin4(resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG));
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.attrs.dim {
                    fg[3] *= 0.85;
                }

                let glyph = self
                    .atlas
                    .get_or_insert(&self.queue, 0, &self.font, self.font_size, cell.ch);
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

        // Proportional UI text baseline centered by cap-height on the header midline.
        let scale = self.scale;
        let header_h = header_height(scale);
        let ui_baseline_y = header_h * 0.5 + self.ui_cap_h * 0.5;

        // Top-left Search group (Figma): icon in shader at CONTENT_INSET,
        // followed by "Search... | eithne" in proportional UI font.
        {
            let mut x = (CONTENT_INSET_L + 16.0) * scale;
            let segments: [(&str, [f32; 4]); 3] = [
                ("Search... ", lin4([0.831, 0.886, 0.918, 0.72])),
                ("| ", lin4([0.831, 0.886, 0.918, 0.42])),
                ("eithne", lin4([0.961, 0.969, 0.980, 0.92])),
            ];
            for (text, color) in segments {
                for ch in text.chars() {
                    let glyph = self.atlas.get_or_insert(
                        &self.queue,
                        1,
                        &self.ui_font,
                        self.ui_font_size,
                        ch,
                    );
                    if glyph.width > 0.0 && glyph.height > 0.0 {
                        let gx = (x + glyph.xmin).round();
                        let gy = (ui_baseline_y - glyph.ymin - glyph.height).round();
                        instances.push(QuadInstance {
                            pos: [gx, gy],
                            size: [glyph.width, glyph.height],
                            uv_min: glyph.uv_min,
                            uv_max: glyph.uv_max,
                            color,
                            mode: 1,
                            _pad: [0; 3],
                        });
                    }
                    x += glyph.advance;
                }
            }
        }

        // Tab labels in proportional UI font (icons & geometric 'x' / '+' are
        // drawn crisply by GLASS_WGSL). Truncate with "..." if needed.
        {
            let start_x = tab_group_x(scale);
            let tab_w = TAB_W_L * scale;
            let tab_gap = TAB_GAP_L * scale;
            let label_offset = 28.0 * scale;
            let max_label_w = tab_w - label_offset - 26.0 * scale;

            for (i, label) in tab_labels.iter().enumerate() {
                let tx = start_x + i as f32 * (tab_w + tab_gap);
                let fg = if i == active_tab {
                    lin4([0.961, 0.969, 0.980, 0.96])
                } else {
                    lin4([0.910, 0.945, 0.965, 0.84])
                };

                // Measure label width and truncate with "..." if it would hit '×'.
                let mut glyphs: Vec<(char, GlyphEntry)> = label
                    .chars()
                    .map(|ch| {
                        (
                            ch,
                            self.atlas.get_or_insert(
                                &self.queue,
                                1,
                                &self.ui_font,
                                self.ui_font_size,
                                ch,
                            ),
                        )
                    })
                    .collect();
                let total_w: f32 = glyphs.iter().map(|(_, g)| g.advance).sum();
                if total_w > max_label_w {
                    let dot = self.atlas.get_or_insert(
                        &self.queue,
                        1,
                        &self.ui_font,
                        self.ui_font_size,
                        '.',
                    );
                    let ellipsis_w = dot.advance * 3.0;
                    let mut acc = 0.0;
                    let mut keep = 0;
                    for (_, g) in &glyphs {
                        if acc + g.advance + ellipsis_w > max_label_w {
                            break;
                        }
                        acc += g.advance;
                        keep += 1;
                    }
                    glyphs.truncate(keep);
                    glyphs.push(('.', dot));
                    glyphs.push(('.', dot));
                    glyphs.push(('.', dot));
                }

                let mut x = tx + label_offset;
                for (_, glyph) in glyphs {
                    if glyph.width > 0.0 && glyph.height > 0.0 {
                        let gx = (x + glyph.xmin).round();
                        let gy = (ui_baseline_y - glyph.ymin - glyph.height).round();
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
                    x += glyph.advance;
                }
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

        // Acquire the render target: surface frame (opaque) or offscreen
        // texture (layered presentation reads it back below).
        let (view_owner, frame) = if self.mode == PresentMode::Layered {
            match &self.offscreen {
                Some(tex) => (
                    tex.create_view(&wgpu::TextureViewDescriptor::default()),
                    None,
                ),
                None => return,
            }
        } else {
            match self.surface.get_current_texture() {
                Ok(f) => {
                    let v = f
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    (v, Some(f))
                }
                Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                    self.surface.configure(&self.device, &self.config);
                    return;
                }
                Err(_) => return,
            }
        };
        let view = &view_owner;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("eithne_encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("eithne_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(if self.acrylic {
                            // Transparent: DWM acrylic shows through.
                            wgpu::Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }
                        } else {
                            wgpu::Color { r: 0.012, g: 0.026, b: 0.052, a: 1.0 }
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            pass.set_pipeline(&self.bg_pipeline);
            pass.set_bind_group(0, &self.bg_bind_group, &[]);
            pass.draw(0..3, 0..1);

            if !instances.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
                pass.draw(0..6, 0..instances.len() as u32);
            }
        }

        if self.mode == PresentMode::Layered {
            // Copy offscreen -> staging (same encoder, submitted once),
            // map, and push via UpdateLayeredWindow.
            let (w, h) = (self.config.width.max(1), self.config.height.max(1));
            let pitch = ((w as usize * 4 + 255) & !255) as u32;
            if let (Some(tex), Some(staging)) = (&self.offscreen, &self.staging) {
                encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: staging,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(pitch),
                            rows_per_image: Some(h),
                        },
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                self.queue.submit(std::iter::once(encoder.finish()));
                let slice = staging.slice(..);
                let (tx, rx) = std::sync::mpsc::channel();
                slice.map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx.send(r);
                });
                let _ = self.device.poll(wgpu::PollType::Wait);
                if let Ok(Ok(())) = rx.recv() {
                    let presented = {
                        let data = slice.get_mapped_range();
                        self.presenter
                            .as_mut()
                            .is_some_and(|p| p.present(&data, w, h, pitch as usize))
                    };
                    staging.unmap();
                    if !presented {
                        // Layered present failed: show the frame on the
                        // surface instead (opaque fallback, next redraw
                        // re-renders straight into it via mode switch).
                        self.mode = PresentMode::Opaque;
                        self.acrylic = false;
                    }
                    return;
                }
            }
            return;
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        if let Some(f) = frame {
            f.present();
        }
    }
}

fn measure_cap_height(font: &Font, font_size: f32) -> f32 {
    let m = font.metrics('H', font_size);
    (m.height as f32).max(font_size * 0.7)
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
    let mut candidates: Vec<String> = vec![
        r"C:\Windows\Fonts\CascadiaMono.ttf".to_string(),
    ];
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        candidates.push(format!(
            r"{local_app}\Microsoft\Windows\Fonts\JetBrainsMonoNerdFont-Regular.ttf"
        ));
    }
    candidates.extend([
        r"C:\Windows\Fonts\consola.ttf".to_string(),
        r"C:\Windows\Fonts\lucon.ttf".to_string(),
        r"C:\Windows\Fonts\cour.ttf".to_string(),
    ]);
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return Ok(font);
        }
    }
    Err("Could not load any monospace font from C:\\Windows\\Fonts".to_string())
}

fn load_ui_font(fallback: &Font) -> Font {
    let candidates = [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return font;
        }
    }
    fallback.clone()
}

const SHADER_WGSL: &str = r#"
struct Uniforms {
    screen_size: vec2<f32>,
    mouse_pos: vec2<f32>,
    flags: vec4<f32>,
    layout_a: vec4<f32>,
    layout_b: vec4<f32>,
    layout_c: vec4<f32>,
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
    let acrylic = uniforms.layout_c.z > 0.5;
    if (in.mode == 0u) {
        if (acrylic) {
            return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
        }
        return in.color;
    }
    let alpha = textureSample(atlas_tex, atlas_samp, in.uv).r;
    let a = in.color.a * alpha;
    if (acrylic) {
        return vec4<f32>(in.color.rgb * a, a);
    }
    return vec4<f32>(in.color.rgb, a);
}
"#;

/// Full-screen background matching the Figma Winter Terminal Redesign:
/// seamless 6-node Winter mesh gradient, no divider line under the header,
/// frosted dark-tinted tabs (crisp white outline on active tab, subtle
/// dark frosted fill on inactive tabs + '+' button), geometric icons,
/// and dark top-right window caption buttons (− □ ×).
const GLASS_WGSL: &str = r#"
struct Uniforms {
    screen_size: vec2<f32>,
    mouse_pos: vec2<f32>,
    flags: vec4<f32>,
    layout_a: vec4<f32>,
    layout_b: vec4<f32>,
    layout_c: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_bg(@builtin(vertex_index) vid: u32) -> VsOut {
    var corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = corners[vid];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = xy * 0.5 + 0.5;
    return out;
}

fn over(dst: vec4<f32>, src: vec4<f32>) -> vec4<f32> {
    let a = src.a + dst.a * (1.0 - src.a);
    if (a <= 0.0001) { return vec4<f32>(0.0); }
    let rgb = (src.rgb * src.a + dst.rgb * dst.a * (1.0 - src.a)) / a;
    return vec4<f32>(rgb, a);
}

fn hash12(p: vec2<f32>) -> f32 {
    let p3 = fract(vec3<f32>(p.xyx) * 0.1031);
    let d = p3 + dot(p3, p3.yzx + 33.33);
    return fract((d.x + d.y) * d.z);
}

fn sd_rbox(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_seg(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

fn blob_ellip(p: vec2<f32>, c: vec2<f32>, r: vec2<f32>) -> f32 {
    let d = (p - c) / r;
    return exp(-dot(d, d) * 2.4);
}

fn inv_step(edge0: f32, edge1: f32, x: f32) -> f32 {
    return 1.0 - smoothstep(edge0, edge1, x);
}

fn lin(hex: vec3<f32>) -> vec3<f32> {
    return pow(hex, vec3<f32>(2.2));
}

fn sd_circle(p: vec2<f32>, r: f32) -> f32 {
    return length(p) - r;
}

fn draw_button(p: vec2<f32>, c: vec2<f32>, kind: u32, mouse: vec2<f32>, s: f32) -> vec4<f32> {
    var acc = vec4<f32>(0.0);
    let hover = inv_step(13.0 * s, 14.0 * s, length(mouse - c));
    var stroke_col = lin(vec3<f32>(0.10, 0.14, 0.18));
    var stroke_a = 0.86;

    if (kind == 2u) {
        let bg_d = sd_rbox(p - c, vec2<f32>(12.0 * s, 12.0 * s), 6.0 * s);
        acc = over(acc, vec4<f32>(lin(vec3<f32>(0.82, 0.24, 0.28)), inv_step(-0.8, 0.8, bg_d) * hover * 0.88));
        stroke_col = mix(stroke_col, vec3<f32>(1.0), hover);
        stroke_a = mix(0.86, 1.0, hover);
    } else {
        let bg_d = sd_rbox(p - c, vec2<f32>(12.0 * s, 12.0 * s), 6.0 * s);
        acc = over(acc, vec4<f32>(vec3<f32>(0.0), inv_step(-0.8, 0.8, bg_d) * hover * 0.08));
    }

    var g = 0.0;
    let hw = 4.2 * s;
    if (kind == 0u) {
        g = inv_step(0.45 * s, 1.15 * s, sd_seg(p, c - vec2<f32>(hw, 0.0), c + vec2<f32>(hw, 0.0)));
    } else if (kind == 1u) {
        let sq = abs(sd_rbox(p - c, vec2<f32>(hw, hw), 0.5 * s));
        g = inv_step(0.40 * s, 1.15 * s, sq);
    } else {
        let d1 = sd_seg(p, c + vec2<f32>(-hw, -hw), c + vec2<f32>(hw, hw));
        let d2 = sd_seg(p, c + vec2<f32>(-hw, hw), c + vec2<f32>(hw, -hw));
        g = inv_step(0.40 * s, 1.15 * s, min(d1, d2));
    }
    acc = over(acc, vec4<f32>(stroke_col, g * stroke_a));
    return acc;
}

fn draw_search_icon(p: vec2<f32>, c: vec2<f32>, s: f32) -> vec4<f32> {
    var acc = vec4<f32>(0.0);
    let col = lin(vec3<f32>(0.831, 0.886, 0.918));
    let lp = p - c + vec2<f32>(1.0 * s, 1.0 * s);
    let ring_d = abs(sd_circle(lp, 4.0 * s));
    acc = over(acc, vec4<f32>(col, inv_step(0.35 * s, 1.1 * s, ring_d) * 0.72));
    let hd = sd_seg(p, c + vec2<f32>(1.8 * s, 1.8 * s), c + vec2<f32>(4.8 * s, 4.8 * s));
    acc = over(acc, vec4<f32>(col, inv_step(0.35 * s, 1.1 * s, hd) * 0.72));
    return acc;
}

fn draw_term_icon(p: vec2<f32>, c: vec2<f32>, col: vec3<f32>, alpha: f32, s: f32) -> vec4<f32> {
    var acc = vec4<f32>(0.0);
    let outline = inv_step(0.35 * s, 1.0 * s, abs(sd_rbox(p - c, vec2<f32>(5.6 * s, 4.3 * s), 1.4 * s)));
    acc = over(acc, vec4<f32>(col, outline * alpha));
    let d1 = sd_seg(p, c + vec2<f32>(-2.8 * s, -1.7 * s), c + vec2<f32>(-0.6 * s, 0.0));
    let d2 = sd_seg(p, c + vec2<f32>(-0.6 * s, 0.0), c + vec2<f32>(-2.8 * s, 1.7 * s));
    let d3 = sd_seg(p, c + vec2<f32>(0.4 * s, 1.7 * s), c + vec2<f32>(2.8 * s, 1.7 * s));
    let g = inv_step(0.3 * s, 0.95 * s, min(min(d1, d2), d3));
    acc = over(acc, vec4<f32>(col, g * alpha));
    return acc;
}

fn draw_close_x(p: vec2<f32>, c: vec2<f32>, col: vec3<f32>, alpha: f32, s: f32) -> vec4<f32> {
    let hw = 3.0 * s;
    let d1 = sd_seg(p, c + vec2<f32>(-hw, -hw), c + vec2<f32>(hw, hw));
    let d2 = sd_seg(p, c + vec2<f32>(-hw, hw), c + vec2<f32>(hw, -hw));
    let g = inv_step(0.35 * s, 1.0 * s, min(d1, d2));
    return vec4<f32>(col, g * alpha);
}

fn draw_plus(p: vec2<f32>, c: vec2<f32>, col: vec3<f32>, alpha: f32, s: f32) -> vec4<f32> {
    let hw = 4.2 * s;
    let d1 = sd_seg(p, c - vec2<f32>(hw, 0.0), c + vec2<f32>(hw, 0.0));
    let d2 = sd_seg(p, c - vec2<f32>(0.0, hw), c + vec2<f32>(0.0, hw));
    let g = inv_step(0.4 * s, 1.05 * s, min(d1, d2));
    return vec4<f32>(col, g * alpha);
}

/// 6-node normalized Winter mesh gradient calibrated to the Figma frame.
fn scene(p: vec2<f32>, size: vec2<f32>) -> vec3<f32> {
    let uv = p / max(size, vec2<f32>(1.0));
    let c_night  = lin(vec3<f32>(0.110, 0.176, 0.247)); // #1C2D3F top-left
    let c_bl     = lin(vec3<f32>(0.251, 0.329, 0.396)); // #405465 bottom-left
    let c_mid    = lin(vec3<f32>(0.294, 0.380, 0.447)); // #4B6172 mid-left bridge
    let c_tr     = lin(vec3<f32>(0.557, 0.710, 0.773)); // #8EB5C5 top-right arctic
    let c_br     = lin(vec3<f32>(0.643, 0.788, 0.847)); // #A4C9D8 bottom-right mist
    let c_snow   = lin(vec3<f32>(0.933, 0.949, 0.965)); // #EEF2F6 right-center bloom

    let w1 = blob_ellip(uv, vec2<f32>(0.10, 0.12), vec2<f32>(0.36, 0.52));
    let w2 = blob_ellip(uv, vec2<f32>(0.08, 0.88), vec2<f32>(0.38, 0.58));
    let w3 = blob_ellip(uv, vec2<f32>(0.38, 0.55), vec2<f32>(0.28, 0.72));
    let w4 = blob_ellip(uv, vec2<f32>(0.86, 0.00), vec2<f32>(0.44, 0.36));
    let w5 = blob_ellip(uv, vec2<f32>(0.98, 0.85), vec2<f32>(0.34, 0.58));
    let w6 = blob_ellip(uv, vec2<f32>(0.73, 0.62), vec2<f32>(0.32, 0.64));
    let sum = w1 + w2 + w3 + w4 + w5 + w6 + 0.0001;
    let col = (c_night * w1 + c_bl * w2 + c_mid * w3 + c_tr * w4 + c_br * w5 + c_snow * w6) / sum;

    // Subtle 1-LSB triangular dither to keep the wide gradient band-free.
    let dither = (hash12(p) - 0.5) * (1.0 / 255.0);
    return max(col + vec3<f32>(dither), vec3<f32>(0.0));
}

@fragment
fn fs_bg(in: VsOut) -> @location(0) vec4<f32> {
    let size = uniforms.screen_size;
    let p = vec2<f32>(in.uv.x, 1.0 - in.uv.y) * size;
    let maxi = uniforms.flags.x;
    let active_tab = uniforms.flags.y;
    let tab_count = uniforms.flags.z;
    let s = max(uniforms.flags.w, 0.5);
    let mouse = uniforms.mouse_pos;

    let acrylic = uniforms.layout_c.z > 0.5;
    let margin = mix(uniforms.layout_a.x, 0.0, maxi);
    let win_r = mix(12.0 * s, 0.0, maxi);
    let d = sd_rbox(p - size * 0.5, size * 0.5 - vec2<f32>(margin), win_r);
    // In opaque mode, DWM CornerPreference::Round handles corner clipping and
    // native drop shadow, so render the mesh edge-to-edge with zero corner artifacts.
    let inside = select(1.0, inv_step(-1.0, 1.0, d), acrylic);

    let mesh = scene(p, size);
    var out = select(vec4<f32>(mesh, 1.0), vec4<f32>(mesh, inside), acrylic);

    let header_h = uniforms.layout_a.y;
    let tab_h = uniforms.layout_a.z;
    let tab_w = uniforms.layout_a.w;
    let tab_gap = uniforms.layout_b.x;
    let content_inset = uniforms.layout_b.y;
    let tab_start_x = uniforms.layout_b.z;
    let tab_new_w = uniforms.layout_b.w;
    let close_right_off = uniforms.layout_c.y;
    let tab_cy = header_h * 0.5;

    // Search magnifier at top-left.
    out = over(out, draw_search_icon(p, vec2<f32>(content_inset + 6.0 * s, tab_cy), s));

    // Frosted dark-tinted pill tabs (Figma):
    // Active tab = darker translucent fill + crisp bright 1px border.
    // Inactive tabs = subtle dark-frosted fill so white text stays readable over light mesh.
    let dark_tint = lin(vec3<f32>(0.047, 0.094, 0.149));
    let snow = lin(vec3<f32>(0.961, 0.969, 0.980));
    let mist = lin(vec3<f32>(0.880, 0.925, 0.955));
    let tab_r = 6.0 * s;

    for (var i = 0u; i < 16u; i++) {
        if (f32(i) >= tab_count) { break; }
        let tx = tab_start_x + f32(i) * (tab_w + tab_gap);
        let tc = vec2<f32>(tx + tab_w * 0.5, tab_cy);
        let td = sd_rbox(p - tc, vec2<f32>(tab_w * 0.5, tab_h * 0.5), tab_r);

        let hovered = mouse.x >= tx && mouse.x <= tx + tab_w
            && mouse.y >= tab_cy - tab_h * 0.5 && mouse.y <= tab_cy + tab_h * 0.5;
        let close_c = vec2<f32>(tx + tab_w - 15.0 * s, tab_cy);
        let close_hovered = hovered && mouse.x >= tx + tab_w - 26.0 * s;

        var fill_a = select(0.22, 0.30, hovered);
        var ring_a = select(0.13, 0.24, hovered);
        var icon_col = mist;
        var icon_a = 0.78;
        var x_a = select(0.62, 0.95, close_hovered);

        if (f32(i) == active_tab) {
            fill_a = 0.28;
            ring_a = 0.38;
            icon_col = snow;
            icon_a = 0.95;
            x_a = select(0.80, 1.0, close_hovered);
        }

        out = over(out, vec4<f32>(dark_tint, inv_step(-0.8, 0.8, td) * fill_a));
        let tring = inv_step(0.35 * s, 1.05 * s, abs(td + 0.5 * s));
        out = over(out, vec4<f32>(snow, tring * ring_a));

        let icon_c = vec2<f32>(tx + 16.0 * s, tab_cy);
        out = over(out, draw_term_icon(p, icon_c, icon_col, icon_a, s));
        out = over(out, draw_close_x(p, close_c, icon_col, x_a, s));
    }

    // '+' New tab button.
    let new_x = tab_start_x + tab_count * (tab_w + tab_gap);
    let new_c = vec2<f32>(new_x + tab_new_w * 0.5, tab_cy);
    let nd = sd_rbox(p - new_c, vec2<f32>(tab_new_w * 0.5, tab_h * 0.5), tab_r);
    let new_hovered = mouse.x >= new_x && mouse.x <= new_x + tab_new_w
        && mouse.y >= tab_cy - tab_h * 0.5 && mouse.y <= tab_cy + tab_h * 0.5;
    out = over(out, vec4<f32>(dark_tint, inv_step(-0.8, 0.8, nd) * select(0.20, 0.30, new_hovered)));
    let nring = inv_step(0.35 * s, 1.05 * s, abs(nd + 0.5 * s));
    out = over(out, vec4<f32>(snow, nring * select(0.13, 0.26, new_hovered)));
    out = over(out, draw_plus(p, new_c, snow, select(0.84, 1.0, new_hovered), s));

    // All three caption buttons (− □ ×) matching chrome_button_centers.
    let close_btn = vec2<f32>(size.x - close_right_off, tab_cy);
    out = over(out, draw_button(p, close_btn - vec2<f32>(60.0 * s, 0.0), 0u, mouse, s));
    out = over(out, draw_button(p, close_btn - vec2<f32>(30.0 * s, 0.0), 1u, mouse, s));
    out = over(out, draw_button(p, close_btn, 2u, mouse, s));

    if (acrylic) {
        let ring = inv_step(0.3, 0.9, abs(d + 0.4));
        out = over(out, vec4<f32>(lin(vec3<f32>(0.110, 0.176, 0.247)), ring * 0.28));
        return vec4<f32>(out.rgb * out.a, out.a);
    }
    return out;
}
"#;
